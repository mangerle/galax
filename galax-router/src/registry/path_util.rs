use std::borrow::Cow;

/// 遍历路径中的非空分段（跳过前导斜杠与连续斜杠）。
#[inline]
pub(crate) fn non_empty_segments(path: &str) -> impl Iterator<Item = &str> + '_ {
    path.split('/').filter(|segment| !segment.is_empty())
}

/// 提取路径中的首个非空分段，空路径返回 `None`。
#[inline]
pub(crate) fn first_non_empty_segment(path: &str) -> Option<&str> {
    non_empty_segments(path).next()
}

/// 单次解析并复用解码结果的 Query 参数集合。
pub(crate) struct ParsedQuery<'a> {
    raw: Option<&'a str>,
    entries: Option<Vec<(Cow<'a, str>, Cow<'a, str>)>>,
}

impl<'a> ParsedQuery<'a> {
    /// 创建惰性解析器：仅在首个 Query 谓词访问时解析整串。
    pub(crate) fn new(raw: Option<&'a str>) -> Self {
        Self { raw, entries: None }
    }

    /// 按键名匹配全部同名参数，任一值满足回调即返回 true（多值 OR 语义）。
    pub(crate) fn matches(
        &mut self,
        target_key: &str,
        check: &mut dyn FnMut(&str) -> bool,
    ) -> bool {
        let Some(raw) = self.raw.filter(|value| !value.is_empty()) else {
            return false;
        };
        let entries = self.entries.get_or_insert_with(|| parse_query(raw));
        entries
            .iter()
            .any(|(key, value)| key == target_key && check(value.as_ref()))
    }
}

fn parse_query<'a>(query_str: &'a str) -> Vec<(Cow<'a, str>, Cow<'a, str>)> {
    let capacity = query_str.bytes().filter(|byte| *byte == b'&').count() + 1;
    let mut entries = Vec::with_capacity(capacity);
    for pair in query_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        entries.push((percent_decode_cow(raw_key), percent_decode_cow(raw_value)));
    }
    entries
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
        Cow::Owned(galax_model::url_util::percent_decode(raw))
    }
}
