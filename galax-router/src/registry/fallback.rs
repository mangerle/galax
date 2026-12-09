use super::RouteEntry;
use std::sync::Arc;

/// 挂载在 Radix Tree 节点的候选路由链
#[derive(Debug)]
pub struct RouteChain<T = ()> {
    /// 候选路由条目列表，按 Order 升序 (数值越小越优先) 排序
    pub routes: Vec<Arc<RouteEntry<T>>>,
}

impl<T> Clone for RouteChain<T> {
    fn clone(&self) -> Self {
        Self {
            routes: self.routes.clone(),
        }
    }
}

/// 回退链条目。
///
/// 树外的冲突路由没有 matchit 路径校验,评估时必须用 [`matches_fallback_path`]
/// 对每条模式做路径约束,否则任意路径的请求都可能命中回退路由并被错误转发。
pub(crate) struct FallbackEntry<T = ()> {
    /// 该条目的路径模式列表(matchit 格式化后,如 `/user/{id}`、`/user/{*path}`),
    /// 评估时按 OR 语义做路径约束；每个条目附带预计算的静态首段前缀，用于快速剪枝。
    pub(crate) paths: Vec<(String, Option<String>)>,
    pub(crate) chain: RouteChain<T>,
}

/// 提取路径模式的静态首段前缀（如 `/api/{*path}` -> `Some("api")`）；
/// 若首段为参数、通配符或根路径 `/` 则返回 `None`。
pub(crate) fn extract_static_first_segment(pattern: &str) -> Option<String> {
    let first = pattern.split('/').find(|s| !s.is_empty())?;
    if first.contains('{') || first.contains('*') {
        None
    } else {
        Some(first.to_string())
    }
}

/// 匹配回退路径模式，按 `collect_params` 决定是否分配参数列表。
/// 当 `collect_params` 为 `false` 时，全路径段校验零堆分配。
pub(crate) fn matches_fallback_path_opt(
    path: &str,
    pattern: &str,
    collect_params: bool,
) -> Option<Vec<(String, String)>> {
    if !collect_params {
        if matches_fallback_path_only(path, pattern) {
            return Some(Vec::new());
        }
        return None;
    }
    matches_fallback_path(path, pattern)
}

/// 零分配判断请求路径是否匹配回退模式（不收集路径参数）。
fn matches_fallback_path_only(path: &str, pattern: &str) -> bool {
    if let Some(rest) = pattern.strip_suffix("{*path}") {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            return true;
        }
        let mut rest_segs = rest.split('/').filter(|s| !s.is_empty());
        let mut path_segs = path.split('/').filter(|s| !s.is_empty());
        loop {
            match (rest_segs.next(), path_segs.next()) {
                (Some(p), Some(a)) => {
                    if !(p.starts_with('{') && p.ends_with('}')) && p != a {
                        return false;
                    }
                }
                (None, _) => return true,
                (Some(_), None) => return false,
            }
        }
    } else if pattern.contains('{') {
        let mut pat_segs = pattern.split('/');
        let mut path_segs = path.split('/');
        loop {
            match (pat_segs.next(), path_segs.next()) {
                (Some(p), Some(a)) => {
                    if !(p.starts_with('{') && p.ends_with('}')) && p != a {
                        return false;
                    }
                }
                (None, None) => return true,
                _ => return false,
            }
        }
    } else {
        path == pattern
    }
}

/// 回退链路径模式匹配:判断请求路径是否落在某条 matchit 风格模式的范围内,
/// 命中时同步收集路径参数(参数段的值与 catch-all 的 `{*path}` 值)。
///
/// 返回 `None` 表示不匹配;`Some(params)` 表示命中,params 为 `(参数名, 值)` 列表
/// (无参数模式为空列表)。树外的冲突路由没有 matchit 校验,此函数同时承担
/// 路径约束与参数提取,否则命中回退链的参数路由会丢失 `{id}` 等参数值:
/// - `{*path}` 结尾 → catch-all:前缀(可能含参数段,如 `/orgs/{org}/{*path}`)段级匹配,
///   参数段值写入结果,剩余路径以 `/` 拼接为 `path` 参数
/// - 含 `{param}` → 参数模式:段数一致且静态段逐一相等,参数段值写入结果
/// - 其余 → 静态精确匹配,无参数
pub(crate) fn matches_fallback_path(path: &str, pattern: &str) -> Option<Vec<(String, String)>> {
    if let Some(rest) = pattern.strip_suffix("{*path}") {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            // 根级 catch-all:整个路径(去前导 /)即为 {*path} 参数
            return Some(vec![(
                "path".to_string(),
                path.trim_start_matches('/').to_string(),
            )]);
        }
        let mut rest_segs = rest.split('/').filter(|s| !s.is_empty());
        let mut path_segs = path.split('/').filter(|s| !s.is_empty());
        let mut params = Vec::new();
        let mut consumed_count = 0;
        loop {
            match (rest_segs.next(), path_segs.next()) {
                (Some(p), Some(a)) => {
                    consumed_count += 1;
                    if p.starts_with('{') && p.ends_with('}') {
                        params.push((p[1..p.len() - 1].to_string(), a.to_string()));
                    } else if p != a {
                        return None;
                    }
                }
                (None, _) => {
                    params.push((
                        "path".to_string(),
                        catch_all_raw_remainder(path, consumed_count),
                    ));
                    return Some(params);
                }
                (Some(_), None) => return None,
            }
        }
    } else if pattern.contains('{') {
        let mut pat_segs = pattern.split('/');
        let mut path_segs = path.split('/');
        let mut params = Vec::new();
        loop {
            match (pat_segs.next(), path_segs.next()) {
                (Some(p), Some(a)) => {
                    if p.starts_with('{') && p.ends_with('}') {
                        params.push((p[1..p.len() - 1].to_string(), a.to_string()));
                    } else if p != a {
                        return None;
                    }
                }
                (None, None) => return Some(params),
                _ => return None,
            }
        }
    } else if path == pattern {
        Some(Vec::new())
    } else {
        None
    }
}

/// 提取 catch-all 前缀匹配后的原始剩余字节作为 `{*path}` 值。
fn catch_all_raw_remainder(path: &str, consumed_segments: usize) -> String {
    let bytes = path.as_bytes();
    let mut nonempty = 0usize;
    let mut pos = 0usize;
    while pos < bytes.len() {
        let seg_end = bytes[pos..]
            .iter()
            .position(|&b| b == b'/')
            .map(|p| pos + p)
            .unwrap_or(bytes.len());
        if seg_end > pos {
            nonempty += 1;
            if nonempty == consumed_segments {
                let after = if seg_end < bytes.len() {
                    seg_end + 1
                } else {
                    seg_end
                };
                return path[after..].to_string();
            }
        }
        pos = seg_end + 1;
    }
    String::new()
}

/// 提取 catch-all 模式的裸前缀:如 `/api/{*path}` -> `/api`,根级 `/{*path}` -> `/`。
pub(crate) fn catch_all_bare_prefix(pattern: &str) -> Option<String> {
    let p = pattern.strip_suffix("{*path}")?;
    let p = p.trim_end_matches('/');
    if p.is_empty() {
        Some("/".to_string())
    } else {
        Some(p.to_string())
    }
}
