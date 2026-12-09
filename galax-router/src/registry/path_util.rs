use std::borrow::Cow;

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

/// 按需对 URL 片段执行百分比解码：若不包含 `%` 与 `+`，直接零拷贝借用返回，消除堆分配。
#[inline]
pub(crate) fn percent_decode_cow(raw: &str) -> Cow<'_, str> {
    if !raw.contains('%') && !raw.contains('+') {
        Cow::Borrowed(raw)
    } else {
        Cow::Owned(galax_common::url_util::percent_decode(raw))
    }
}

/// 零 HashMap 分配的 Query 参数单次扫描匹配：
/// 按 `&` 分割原始 `query_str`，对键名匹配 `target_key` 的全部同名参数逐一解码并执行 `check` 回调，
/// 任一命中即返回 `true`（多值 OR 语义，与 Header 匹配保持一致）。
pub(crate) fn match_query_param_zero_alloc(
    query_str: &str,
    target_key: &str,
    check: &mut dyn FnMut(&str) -> bool,
) -> bool {
    for pair in query_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_k = percent_decode_cow(raw_k);
        if decoded_k == target_key {
            let decoded_v = percent_decode_cow(raw_v);
            if check(decoded_v.as_ref()) {
                return true;
            }
        }
    }
    false
}
