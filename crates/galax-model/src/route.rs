use crate::plugin::PluginDefinition;
use crate::predicates::Predicates;
use crate::retry::RetryConfig;
use crate::static_site::StaticMountMode;
use crate::timeout::TimeoutConfig;
use serde::{Deserialize, Serialize};

/// 路由定义，对应配置文件中的静态或动态路由配置结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteDefinition {
    /// 路由唯一标识
    pub id: String,
    /// 路由目标 URI，例如 "lb://user-service" 或 "https://api.example.com"
    pub uri: String,
    /// 路由匹配优先级，数值越小越优先，默认为 0
    #[serde(default)]
    pub order: i32,
    /// 路由断言集合(路径/方法/请求头),各维度按各自语义匹配,详见 [`Predicates`]。
    /// 省略时表示不约束任何维度。
    #[serde(default)]
    pub predicates: Predicates,
    /// 结构化插件配置列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginDefinition>,
    /// 裁剪前 N 个路径前缀分段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_prefix: Option<usize>,
    /// 精确裁剪第 N 个路径前缀分段 (1-indexed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_index: Option<usize>,
    /// 静态资源路由的挂载语义（仅 `static://` 路由可用；默认 `root`，`alias` 自动裁剪匹配前缀）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub static_mount: Option<StaticMountMode>,
    /// 路由级连接与超时细粒度配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutConfig>,
    /// 路由级上游重试与弹性策略配置（优先于服务级配置）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryConfig>,
    /// 是否启用 gRPC-Web（含二进制 `application/grpc-web[+proto]` 与 `application/grpc-web-text` Base64）桥接。
    #[serde(default)]
    pub grpc_web: bool,
}

impl RouteDefinition {
    /// 创建一个新的便捷路由定义，默认断言路径为 "/**"，插件列表为空，超时、前缀裁剪与静态挂载配置为空。
    pub fn new(id: impl Into<String>, uri: impl Into<String>) -> Self {
        let predicates = Predicates {
            path: Some(vec!["/**".to_string()]),
            ..Default::default()
        };
        Self {
            id: id.into(),
            uri: uri.into(),
            order: 0,
            predicates,
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            static_mount: None,
            timeout: None,
            retry: None,
            grpc_web: false,
        }
    }
}

/// 计算静态 alias 挂载路由路径模式对应的挂载前缀段数。
///
/// 规则：统计路径模式中除末尾通配符段（`*` / `**` / `{*name}`）之外的全部非空路径段。
/// 例如 `/test/**` 与 `/test` 均为 1 段，`/a/b/{id}/**` 为 3 段，`/**` 与 `/` 为 0 段。
/// 该段数用于 alias 语义在请求期从请求路径中裁剪挂载前缀（与 Nginx `alias` 对齐）。
pub fn static_alias_prefix_segments(pattern: &str) -> usize {
    let mut segments: Vec<&str> = pattern
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let is_trailing_wildcard = segments.last().is_some_and(|segment| {
        *segment == "*" || *segment == "**" || (segment.starts_with("{*") && segment.ends_with('}'))
    });
    if is_trailing_wildcard {
        segments.pop();
    }
    segments.len()
}

/// 校验路径模式中的裸通配符（花括号外）只能作为末尾独立分段（`/*` 或 `/**`）。
///
/// 路由层只将末尾的 `/*` / `/**` 翻译为 `matchit` 单段参数或多段 catch-all；
/// 其他位置的裸 `*`（如 `/a/**/b`、`/a/{id}*`、`/a/***`）会被按字面量注册而永远无法命中。
/// 该纯函数供配置校验与路由注册阶段共用，避免两处规则分叉产生静默死路由。
pub fn is_valid_wildcard_placement(pattern: &str) -> bool {
    let core = strip_trailing_wildcard(pattern).unwrap_or(pattern);
    let mut in_param = false;
    for byte in core.bytes() {
        match byte {
            b'{' => in_param = true,
            b'}' => in_param = false,
            b'*' if !in_param => return false,
            _ => {}
        }
    }
    true
}

/// 剥离末尾合法的独立通配符分段（`/*`、`/**`，兼容无前导斜杠的 `*` / `**` 写法）。
fn strip_trailing_wildcard(pattern: &str) -> Option<&str> {
    for suffix in ["/**", "/*"] {
        if let Some(core) = pattern.strip_suffix(suffix) {
            return Some(core);
        }
    }
    if let Some(core) = pattern.strip_suffix("**")
        && (core.is_empty() || core.ends_with('/'))
    {
        return Some(core);
    }
    if let Some(core) = pattern.strip_suffix('*')
        && (core.is_empty() || core.ends_with('/'))
    {
        return Some(core);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_static_alias_prefix_segments_rule() {
        assert_eq!(static_alias_prefix_segments("/test/**"), 1);
        assert_eq!(static_alias_prefix_segments("/test"), 1);
        assert_eq!(static_alias_prefix_segments("/a/b/{id}/**"), 3);
        assert_eq!(static_alias_prefix_segments("/a/*"), 1);
        assert_eq!(static_alias_prefix_segments("/**"), 0);
        assert_eq!(static_alias_prefix_segments("/"), 0);
    }

    #[test]
    fn test_wildcard_placement_validation() {
        for valid in [
            "/api/**",
            "/api/*",
            "/api/{id}",
            "/api/{*path}",
            "/a/b/*",
            "/a/b/**",
            "/**",
            "/*",
            "**",
            "*",
            "api/**",
        ] {
            assert!(
                is_valid_wildcard_placement(valid),
                "合法路径模式 [{}] 不应被拒绝",
                valid
            );
        }
        for invalid in [
            "/a/**/b",
            "/user/**/",
            "/a/*/b",
            "/a/{id}*",
            "/api/foo*",
            "/a/***",
            "/a/*/b/*",
            "/a/**/b/**",
        ] {
            assert!(
                !is_valid_wildcard_placement(invalid),
                "非法路径模式 [{}] 必须被拒绝",
                invalid
            );
        }
    }
}
