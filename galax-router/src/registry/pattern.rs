use std::sync::Arc;

use super::path::first_non_empty_segment;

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

/// 提取 catch-all 模式的裸前缀:如 `/api/{*path}` -> `/api`,根级 `/{*path}` -> `/`。
pub(crate) fn catch_all_bare_prefix(pattern: &str) -> Option<String> {
    let (prefix, _) = split_catch_all_pattern(pattern)?;
    if prefix.is_empty() {
        Some("/".to_string())
    } else {
        Some(prefix.to_string())
    }
}

/// 格式化路径，使之与 matchit 兼容。
/// - `"/api/**"` 转换为多段 catch-all `"/api/{*path}"`(匹配任意层级)
/// - `"/api/*"` 转换为单段参数 `"/api/{seg}"`(仅匹配单段,与 Spring 语义一致)
pub(crate) fn format_matchit_path(pattern: &str) -> String {
    let mut p = pattern.to_string();
    if !p.starts_with('/') {
        p.insert(0, '/');
    }
    let prefix = |rest: &str| -> Option<String> {
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }
    };
    if let Some(rest) = p.strip_suffix("/**") {
        return match prefix(rest) {
            None => "/{*path}".to_string(),
            Some(prefix) => format!("{prefix}/{{*path}}"),
        };
    }
    if let Some(rest) = p.strip_suffix("/*") {
        return match prefix(rest) {
            None => "/{seg}".to_string(),
            Some(prefix) => format!("{prefix}/{{seg}}"),
        };
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
