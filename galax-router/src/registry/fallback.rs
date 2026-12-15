use super::RouteEntry;
use super::path_util::{first_non_empty_segment, non_empty_segments};
use std::sync::Arc;

/// 挂载在 Radix Tree 节点的候选路由链（使用紧凑不可变切片共享，消除重复 Vec 克隆）。
#[derive(Debug)]
pub(crate) struct RouteChain<T = ()> {
    /// 候选路由条目切片，按 Order 升序 (数值越小越优先) 排序
    pub(crate) routes: Arc<[Arc<RouteEntry<T>>]>,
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
/// 对模式做路径约束,否则任意路径的请求都可能命中回退路由并被错误转发。
pub(crate) struct FallbackEntry<T = ()> {
    /// 该条目的路径模式(matchit 格式化后,如 `/user/{id}`、`/user/{*path}`)。
    pub(crate) pattern: Arc<str>,
    /// 预计算的静态首段前缀，用于快速剪枝；首段为参数或通配符时为 `None`。
    pub(crate) first_segment: Option<Arc<str>>,
    pub(crate) chain: RouteChain<T>,
}

/// 提取路径模式的静态首段前缀（如 `/api/{*path}` -> `Some("api")`）；
/// 若首段为参数、通配符或根路径 `/` 则返回 `None`。
pub(crate) fn extract_static_first_segment(pattern: &str) -> Option<Arc<str>> {
    let first = first_non_empty_segment(pattern)?;
    if first.contains('{') || first.contains('*') {
        None
    } else {
        Some(Arc::from(first))
    }
}

/// 将 catch-all 路径模式拆分为（不含末尾 catch-all 段的前缀, 参数名）。
///
/// 支持 `matchit` 允许的任意参数名：`/api/{*path}` -> `Some(("/api", "path"))`，
/// `/{*rest}` -> `Some(("", "rest"))`；非 catch-all 模式返回 `None`。
/// 全模块统一通过本函数识别 catch-all，避免硬编码参数名导致树内与回退链语义分叉。
pub(crate) fn split_catch_all_pattern(pattern: &str) -> Option<(&str, &str)> {
    let last_segment_start = pattern.rfind('/')?;
    let last_segment = &pattern[last_segment_start + 1..];
    let name = last_segment.strip_prefix("{*")?.strip_suffix('}')?;
    if name.is_empty() || name.contains(['{', '}', '*']) {
        return None;
    }
    let prefix = pattern[..last_segment_start].trim_end_matches('/');
    Some((prefix, name))
}

/// 提取单段参数名（`{id}` -> `Some("id")`）。
fn extract_param_name(segment: &str) -> Option<&str> {
    segment.strip_prefix('{')?.strip_suffix('}')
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
    if let Some((prefix, catch_all_name)) = split_catch_all_pattern(pattern) {
        if prefix.is_empty() {
            if let Some(params) = params.as_mut() {
                params.push((
                    catch_all_name.to_string(),
                    path.trim_start_matches('/').to_string(),
                ));
            }
            return Some(params.unwrap_or_default());
        }
        let mut rest_segs = non_empty_segments(prefix);
        let mut path_segs = non_empty_segments(path);
        let mut consumed_count = 0;
        loop {
            match (rest_segs.next(), path_segs.next()) {
                (Some(pattern_seg), Some(path_seg)) => {
                    consumed_count += 1;
                    if let Some(param_name) = extract_param_name(pattern_seg) {
                        if let Some(params) = params.as_mut() {
                            params.push((param_name.to_string(), path_seg.to_string()));
                        }
                    } else if pattern_seg != path_seg {
                        return None;
                    }
                }
                (None, _) => {
                    if let Some(params) = params.as_mut() {
                        params.push((
                            catch_all_name.to_string(),
                            catch_all_raw_remainder(path, consumed_count),
                        ));
                    }
                    return Some(params.unwrap_or_default());
                }
                (Some(_), None) => return None,
            }
        }
    } else if pattern.contains('{') {
        let mut pattern_segs = non_empty_segments(pattern);
        let mut path_segs = non_empty_segments(path);
        loop {
            match (pattern_segs.next(), path_segs.next()) {
                (Some(pattern_seg), Some(path_seg)) => {
                    if let Some(param_name) = extract_param_name(pattern_seg) {
                        if let Some(params) = params.as_mut() {
                            params.push((param_name.to_string(), path_seg.to_string()));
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
    let (prefix, _) = split_catch_all_pattern(pattern)?;
    if prefix.is_empty() {
        Some("/".to_string())
    } else {
        Some(prefix.to_string())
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

    #[test]
    fn test_split_catch_all_pattern_accepts_arbitrary_name() {
        assert_eq!(
            split_catch_all_pattern("/api/{*rest}"),
            Some(("/api", "rest"))
        );
        assert_eq!(split_catch_all_pattern("/{*rest}"), Some(("", "rest")));
        assert_eq!(split_catch_all_pattern("/api/{id}"), None);
        assert_eq!(split_catch_all_pattern("/api/**"), None);
        assert_eq!(
            catch_all_bare_prefix("/api/{*rest}").as_deref(),
            Some("/api")
        );
        assert_eq!(catch_all_bare_prefix("/{*rest}").as_deref(), Some("/"));
    }

    #[test]
    fn test_named_catch_all_matches_fallback_path() {
        assert_eq!(
            matches_fallback_path_opt("/a/b/c", "/a/{*rest}", true),
            Some(vec![("rest".to_string(), "b/c".to_string())])
        );
        assert_eq!(
            matches_fallback_path_opt("/a", "/a/{*rest}", true),
            Some(vec![("rest".to_string(), "".to_string())])
        );
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use matchit::Router as MatchitRouter;
    use proptest::prelude::*;

    const STATIC_SEGMENTS: [&str; 3] = ["a", "b", "c"];

    fn build_pattern(prefix_spec: &[(bool, usize)]) -> String {
        let segments: Vec<String> = prefix_spec
            .iter()
            .enumerate()
            .map(|(idx, (is_param, static_choice))| {
                if *is_param {
                    format!("{{p{idx}}}")
                } else {
                    STATIC_SEGMENTS[*static_choice % STATIC_SEGMENTS.len()].to_string()
                }
            })
            .collect();
        if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        }
    }

    proptest! {
        #[test]
        fn fallback_param_pattern_parity_with_matchit(
            prefix_spec in prop::collection::vec((any::<bool>(), 0usize..3), 0..4),
            path_choices in prop::collection::vec(0usize..3, 0..5),
        ) {
            let pattern = build_pattern(&prefix_spec);
            let mut router = MatchitRouter::new();
            let inserted = router.insert(&pattern, ());
            prop_assume!(inserted.is_ok());

            let path = if path_choices.is_empty() {
                "/".to_string()
            } else {
                let segments: Vec<&str> = path_choices
                    .iter()
                    .map(|choice| STATIC_SEGMENTS[*choice % STATIC_SEGMENTS.len()])
                    .collect();
                format!("/{}", segments.join("/"))
            };

            let tree = router.at(&path);
            let fallback = matches_fallback_path_opt(&path, &pattern, true);
            prop_assert_eq!(tree.is_ok(), fallback.is_some(), "模式 [{}] 路径 [{}]", pattern, path);
            if let (Ok(matched), Some(fallback_params)) = (tree, fallback) {
                let tree_params: Vec<(String, String)> = matched
                    .params
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect();
                prop_assert_eq!(tree_params, fallback_params, "模式 [{}] 路径 [{}]", pattern, path);
            }
        }

        #[test]
        fn fallback_catchall_parity_with_matchit(
            prefix_spec in prop::collection::vec((any::<bool>(), 0usize..3), 0..3),
            path_prefix_choices in prop::collection::vec(0usize..3, 0..3),
            tail in prop::collection::vec(prop::sample::select(vec!["a", "b", "c"]), 1..4),
        ) {
            prop_assume!(prefix_spec.len() == path_prefix_choices.len());
            let mut pattern = build_pattern(&prefix_spec);
            let path_prefix: Vec<&str> = prefix_spec
                .iter()
                .zip(path_prefix_choices.iter())
                .map(|((is_param, static_choice), path_choice)| {
                    if *is_param {
                        STATIC_SEGMENTS[*path_choice % STATIC_SEGMENTS.len()]
                    } else {
                        STATIC_SEGMENTS[*static_choice % STATIC_SEGMENTS.len()]
                    }
                })
                .collect();
            let path_segments: Vec<&str> = path_prefix
                .into_iter()
                .chain(tail.iter().copied())
                .collect();
            let path = format!("/{}", path_segments.join("/"));
            if pattern == "/" {
                pattern = "/{*rest}".to_string();
            } else {
                pattern.push_str("/{*rest}");
            }

            let mut router = MatchitRouter::new();
            let inserted = router.insert(&pattern, ());
            prop_assume!(inserted.is_ok());

            let tree = router.at(&path);
            let fallback = matches_fallback_path_opt(&path, &pattern, true);
            prop_assert!(tree.is_ok() && fallback.is_some(), "模式 [{}] 路径 [{}]", pattern, path);
            if let (Ok(matched), Some(fallback_params)) = (tree, fallback) {
                let tree_params: Vec<(String, String)> = matched
                    .params
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect();
                prop_assert_eq!(tree_params, fallback_params, "模式 [{}] 路径 [{}]", pattern, path);
            }
        }
    }
}
