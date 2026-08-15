use std::collections::HashMap;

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

/// 校验路径模式中的裸通配符(花括号外)只能出现在末尾段(/** 或 /*)。
///
/// matchit 只识别 `{param}`/`{*param}` 与末尾段的 `*` 语义;模式中间的
/// `*`/`**`(如 `/a/**/b`、`/user/**/`)会被按字面量注册,路由永不匹配。
/// 返回 false 时调用方应显式告警,避免静默死路由。
pub(crate) fn validate_wildcard_placement(pattern: &str) -> bool {
    let mut in_param = false;
    let bytes = pattern.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => in_param = true,
            b'}' => in_param = false,
            b'*' if !in_param && bytes[i..].iter().any(|&x| x != b'*') => return false,
            _ => {}
        }
    }
    true
}

/// 把 query 字符串 (例如 "foo=bar&env=gray") 解析为 key → value 映射,
/// 供单个请求内的全部 query 谓词复用(见 `match_route` 的惰性缓存)。
pub(crate) fn parse_query_params(query_str: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (
                galax_common::url_util::percent_decode(k),
                galax_common::url_util::percent_decode(v),
            ),
            None => (galax_common::url_util::percent_decode(pair), String::new()),
        };
        map.entry(k).or_insert(v);
    }
    map
}
