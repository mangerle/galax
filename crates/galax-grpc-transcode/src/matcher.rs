//! REST 路径模板匹配器与不可变 `GrpcTranscodeRegistry`。
//!
//! 完整支持 `google.api.http` 路径模板语法：
//! - 简单字段参数：`{id}`、`{order.id}`；
//! - 多段通配子模板：`{name=projects/*/orders/*}`、`{name=items/**}`。

use std::sync::Arc;

use galax_model::GrpcTranscodeServiceConfig;

use crate::descriptor::{ResolvedHttpBinding, load_service_bindings};
use crate::error::TranscodeResult;

/// 参数子模板内部的单个匹配段。
#[derive(Debug, Clone, PartialEq, Eq)]
enum WildcardPart {
    Literal(String),
    /// 单段通配符 `*`
    Single,
    /// 多段尾通配符 `**`
    CatchAll,
}

/// 路径模板分段定义（花括号内允许包含 `/`）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateSegment {
    Literal(String),
    Param {
        name: String,
        pattern: Vec<WildcardPart>,
    },
}

/// 预编译的单个 HTTP → gRPC 转码绑定（托管于 `CompiledRoute`，实现单次路由匹配直取）。
#[derive(Clone)]
pub struct CompiledTranscodeBinding {
    pub binding: Arc<ResolvedHttpBinding>,
    segments: Arc<[TemplateSegment]>,
}

impl CompiledTranscodeBinding {
    /// 直接针对已命中的绑定提取路径参数，避免回退扫描整张注册表。
    pub fn extract_path_params(&self, path: &str) -> Option<Vec<(String, String)>> {
        let req_segs: Vec<&str> = path
            .trim_start_matches('/')
            .trim_end_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        match_segments(&self.segments, &req_segs)
    }
}

/// 命中一条 HTTP → gRPC 转码绑定后的匹配结果。
#[derive(Debug, Clone)]
pub struct TranscodeMatch {
    pub binding: Arc<ResolvedHttpBinding>,
    pub path_params: Vec<(String, String)>,
}

/// 不可变 gRPC 自动转码注册表（托管于 `ArcSwap`，热路径零锁匹配）。
#[derive(Default)]
pub struct GrpcTranscodeRegistry {
    entries: Vec<CompiledTranscodeBinding>,
}

impl GrpcTranscodeRegistry {
    /// 从动态配置中的 `grpc_transcode_services` 编译不可变转码注册表。
    pub fn compile(configs: &[GrpcTranscodeServiceConfig]) -> TranscodeResult<Self> {
        let mut entries = Vec::new();
        for cfg in configs {
            if !cfg.enabled {
                continue;
            }
            let bindings = load_service_bindings(cfg)?;
            for b in bindings {
                let segments: Arc<[TemplateSegment]> = parse_path_template(&b.path_template).into();
                entries.push(CompiledTranscodeBinding {
                    binding: Arc::new(b),
                    segments,
                });
            }
        }
        Ok(Self { entries })
    }

    /// 当前是否未注册任何转码绑定（数据面热路径零开销快逃逸）。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 返回当前已编译的转码路由总数。
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 遍历全部已编译的 HTTP → gRPC 预编译绑定（供网关控制面直接嵌入主路由树 `CompiledRoute`）。
    pub fn iter_compiled(&self) -> impl Iterator<Item = &CompiledTranscodeBinding> {
        self.entries.iter()
    }

    /// 遍历全部已编译的 HTTP → gRPC 绑定（供网关控制面展开为主路由树的一等条目）。
    pub fn iter_bindings(&self) -> impl Iterator<Item = &ResolvedHttpBinding> {
        self.entries.iter().map(|e| e.binding.as_ref())
    }

    /// 按 HTTP 方法与请求路径匹配转码绑定并提取路径参数（支持 `{id}`、`{order.id}` 与多段 `{name=projects/*/orders/*}` / `{name=items/**}`）。
    pub fn match_request(&self, http_method: &str, path: &str) -> Option<TranscodeMatch> {
        if self.entries.is_empty() {
            return None;
        }
        let req_segs: Vec<&str> = path
            .trim_start_matches('/')
            .trim_end_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();

        for entry in &self.entries {
            if !entry.binding.http_method.eq_ignore_ascii_case(http_method) {
                continue;
            }
            if let Some(params) = match_segments(&entry.segments, &req_segs) {
                return Some(TranscodeMatch {
                    binding: Arc::clone(&entry.binding),
                    path_params: params,
                });
            }
        }
        None
    }
}

/// 将 `google.api.http` 路径模板转换为 `galax-router` 兼容的路径模式。
///
/// - `{id}` / `{order.id}` -> `{id}` / `{order_id}`；
/// - `{name=projects/*/orders/*}` -> `projects/{_p0}/orders/{_p1}`（保留完整段数，避免前置 404）；
/// - `{name=items/**}` -> `items/**`（末尾多段通配，与 `galax-router` 校验契约一致）。
pub fn to_router_pattern(template: &str) -> String {
    let segments = parse_path_template(template);
    if segments.is_empty() {
        return "/".to_string();
    }
    let mut out = String::with_capacity(template.len() + 8);
    let mut param_idx = 0usize;
    for seg in segments {
        match seg {
            TemplateSegment::Literal(lit) => {
                out.push('/');
                out.push_str(&lit);
            }
            TemplateSegment::Param { name, pattern } => {
                if pattern.len() == 1 && matches!(pattern[0], WildcardPart::Single) {
                    out.push('/');
                    out.push('{');
                    for ch in name.chars() {
                        if ch.is_ascii_alphanumeric() || ch == '_' {
                            out.push(ch);
                        } else {
                            out.push('_');
                        }
                    }
                    out.push('}');
                    continue;
                }
                for part in pattern {
                    out.push('/');
                    match part {
                        WildcardPart::Literal(lit) => out.push_str(&lit),
                        WildcardPart::Single => {
                            out.push_str(&format!("{{_p{param_idx}}}"));
                            param_idx += 1;
                        }
                        WildcardPart::CatchAll => {
                            out.push_str("**");
                            return out;
                        }
                    }
                }
            }
        }
    }
    out
}

/// 花括号感知的模板切分器：保留 `{name=projects/*/orders/*}` 为完整单段。
fn split_template_segments(template: &str) -> Vec<&str> {
    let trimmed = template.trim_start_matches('/').trim_end_matches('/');
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => {
                if start < idx {
                    out.push(&trimmed[start..idx]);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < trimmed.len() {
        out.push(&trimmed[start..]);
    }
    out
}

fn parse_path_template(template: &str) -> Vec<TemplateSegment> {
    split_template_segments(template)
        .into_iter()
        .map(|seg| {
            if let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                let (name, raw_pattern) = match inner.split_once('=') {
                    Some((n, p)) => (n.trim(), p.trim()),
                    None => (inner.trim(), "*"),
                };
                let pattern = raw_pattern
                    .trim_start_matches('/')
                    .trim_end_matches('/')
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(|p| match p {
                        "**" => WildcardPart::CatchAll,
                        "*" => WildcardPart::Single,
                        lit => WildcardPart::Literal(lit.to_string()),
                    })
                    .collect::<Vec<_>>();
                let pattern = if pattern.is_empty() {
                    vec![WildcardPart::Single]
                } else {
                    pattern
                };
                TemplateSegment::Param {
                    name: name.to_string(),
                    pattern,
                }
            } else {
                TemplateSegment::Literal(seg.to_string())
            }
        })
        .collect()
}

fn match_segments(
    template: &[TemplateSegment],
    req_segs: &[&str],
) -> Option<Vec<(String, String)>> {
    let mut params = Vec::new();
    let mut req_idx = 0usize;

    for (tmpl_idx, seg) in template.iter().enumerate() {
        match seg {
            TemplateSegment::Literal(lit) => {
                if req_segs.get(req_idx).copied() != Some(lit.as_str()) {
                    return None;
                }
                req_idx += 1;
            }
            TemplateSegment::Param { name, pattern } => {
                let mut captured = Vec::with_capacity(pattern.len());
                for (part_idx, part) in pattern.iter().enumerate() {
                    match part {
                        WildcardPart::Literal(lit) => {
                            if req_segs.get(req_idx).copied() != Some(lit.as_str()) {
                                return None;
                            }
                            captured.push(lit.clone());
                            req_idx += 1;
                        }
                        WildcardPart::Single => {
                            let actual = *req_segs.get(req_idx)?;
                            captured.push(galax_model::url_util::percent_decode_preserving_plus(
                                actual,
                            ));
                            req_idx += 1;
                        }
                        WildcardPart::CatchAll => {
                            let is_last_part = part_idx + 1 == pattern.len();
                            let is_last_seg = tmpl_idx + 1 == template.len();
                            if !is_last_part || !is_last_seg {
                                return None;
                            }
                            if req_idx >= req_segs.len() {
                                return None;
                            }
                            for actual in &req_segs[req_idx..] {
                                captured.push(
                                    galax_model::url_util::percent_decode_preserving_plus(actual),
                                );
                            }
                            req_idx = req_segs.len();
                        }
                    }
                }
                params.push((name.clone(), captured.join("/")));
            }
        }
    }

    if req_idx == req_segs.len() {
        Some(params)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_segment_wildcard_templates_convert_and_match() {
        assert_eq!(
            to_router_pattern("/v1/{name=projects/*/orders/*}"),
            "/v1/projects/{_p0}/orders/{_p1}"
        );
        assert_eq!(to_router_pattern("/v1/{name=items/**}"), "/v1/items/**");
        assert_eq!(
            to_router_pattern("/v1/orders/{order.id}"),
            "/v1/orders/{order_id}"
        );

        let multi = parse_path_template("/v1/{name=projects/*/orders/*}");
        let params = match_segments(&multi, &["v1", "projects", "acme", "orders", "42"])
            .expect("多段通配模板应匹配");
        assert_eq!(
            params,
            vec![("name".to_string(), "projects/acme/orders/42".to_string())]
        );
        assert!(match_segments(&multi, &["v1", "orders", "42"]).is_none());

        let catchall = parse_path_template("/v1/{name=items/**}");
        let params2 = match_segments(&catchall, &["v1", "items", "a", "b", "c"])
            .expect("末尾 ** 模板应匹配多段路径");
        assert_eq!(
            params2,
            vec![("name".to_string(), "items/a/b/c".to_string())]
        );

        let plus_tmpl = parse_path_template("/v1/users/{email}");
        let plus_params =
            match_segments(&plus_tmpl, &["v1", "users", "a+b%2Bc"]).expect("含加号路径参数应匹配");
        assert_eq!(
            plus_params,
            vec![("email".to_string(), "a+b+c".to_string())],
            "URL 路径参数中的 '+' 不得被误解码为空格"
        );
    }
}
