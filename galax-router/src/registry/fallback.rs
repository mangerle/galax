use super::RouteEntry;
use std::sync::Arc;

/// 挂载在 Radix Tree 节点的候选路由链（使用紧凑不可变切片共享，消除重复 Vec 克隆）。
#[derive(Debug)]
pub struct RouteChain<T = ()> {
    /// 候选路由条目切片，按 Order 升序 (数值越小越优先) 排序
    pub routes: Arc<[Arc<RouteEntry<T>>]>,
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
/// 树外的冲突路由没有 matchit 路径校验,评估时必须用 [`matches_fallback_path_opt`]
/// 对每条模式做路径约束,否则任意路径的请求都可能命中回退路由并被错误转发。
pub(crate) struct FallbackEntry<T = ()> {
    /// 该条目的路径模式列表(matchit 格式化后,如 `/user/{id}`、`/user/{*path}`),
    /// 评估时按 OR 语义做路径约束；每个条目附带预计算的静态首段前缀，用于快速剪枝。
    pub(crate) paths: Vec<(Arc<str>, Option<Arc<str>>)>,
    pub(crate) chain: RouteChain<T>,
}

/// 提取路径模式的静态首段前缀（如 `/api/{*path}` -> `Some("api")`）；
/// 若首段为参数、通配符或根路径 `/` 则返回 `None`。
pub(crate) fn extract_static_first_segment(pattern: &str) -> Option<Arc<str>> {
    let first = pattern.split('/').find(|s| !s.is_empty())?;
    if first.contains('{') || first.contains('*') {
        None
    } else {
        Some(Arc::from(first))
    }
}

/// 匹配回退路径模式，按 `collect_params` 决定是否收集参数列表。
///
/// 参数模式与 catch-all 共用同一段级匹配实现，并统一过滤空路径段。这样
/// `/a//b` 在两条匹配路径上的语义一致，不会因是否触发回退链而改变命中结果。
pub(crate) fn matches_fallback_path_opt(
    path: &str,
    pattern: &str,
    collect_params: bool,
) -> Option<Vec<(String, String)>> {
    match_fallback_path(path, pattern, collect_params)
}

fn match_fallback_path(path: &str, pattern: &str, collect: bool) -> Option<Vec<(String, String)>> {
    let mut params = collect.then(Vec::new);
    if let Some(rest) = pattern.strip_suffix("{*path}") {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            if let Some(params) = params.as_mut() {
                params.push(("path".to_string(), path.trim_start_matches('/').to_string()));
            }
            return Some(params.unwrap_or_default());
        }
        let mut rest_segs = rest.split('/').filter(|segment| !segment.is_empty());
        let mut path_segs = path.split('/').filter(|segment| !segment.is_empty());
        let mut consumed_count = 0;
        loop {
            match (rest_segs.next(), path_segs.next()) {
                (Some(pattern_seg), Some(path_seg)) => {
                    consumed_count += 1;
                    if pattern_seg.starts_with('{') && pattern_seg.ends_with('}') {
                        if let Some(params) = params.as_mut() {
                            params.push((
                                pattern_seg[1..pattern_seg.len() - 1].to_string(),
                                path_seg.to_string(),
                            ));
                        }
                    } else if pattern_seg != path_seg {
                        return None;
                    }
                }
                (None, _) => {
                    if let Some(params) = params.as_mut() {
                        params.push((
                            "path".to_string(),
                            catch_all_raw_remainder(path, consumed_count),
                        ));
                    }
                    return Some(params.unwrap_or_default());
                }
                (Some(_), None) => return None,
            }
        }
    } else if pattern.contains('{') {
        let mut pattern_segs = pattern.split('/').filter(|segment| !segment.is_empty());
        let mut path_segs = path.split('/').filter(|segment| !segment.is_empty());
        loop {
            match (pattern_segs.next(), path_segs.next()) {
                (Some(pattern_seg), Some(path_seg)) => {
                    if pattern_seg.starts_with('{') && pattern_seg.ends_with('}') {
                        if let Some(params) = params.as_mut() {
                            params.push((
                                pattern_seg[1..pattern_seg.len() - 1].to_string(),
                                path_seg.to_string(),
                            ));
                        }
                    } else if pattern_seg != path_seg {
                        return None;
                    }
                }
                (None, None) => return Some(params.unwrap_or_default()),
                _ => return None,
            }
        }
    } else if path == pattern {
        Some(params.unwrap_or_default())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_param_and_catchall_filter_empty_segments_consistently() {
        assert!(matches_fallback_path_opt("/a//b", "/a/{id}", false).is_some());
        assert_eq!(
            matches_fallback_path_opt("/a//b", "/a/{id}", true),
            Some(vec![("id".to_string(), "b".to_string())])
        );
        assert!(matches_fallback_path_opt("/a//b", "/a/{*path}", false).is_some());
        let params =
            matches_fallback_path_opt("/a//b", "/a/{*path}", true).expect("catch-all 应匹配");
        assert_eq!(params.len(), 1);
        assert!(params[0].1.ends_with('b'));
    }
}
