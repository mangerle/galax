use std::borrow::Cow;
use std::cell::OnceCell;

use galax_model::url_util::percent_decode;

/// 单次惰性解析并复用解码结果的只读 Query 参数集合。
///
/// 使用 [`OnceCell`] 替代 `Option + &mut self`，使所有查询接口仅需 `&self` 共享只读借用，
/// 彻底消除 `RouterExprCtx` 对 `RefCell` 的依赖。
pub(crate) struct ParsedQuery<'a> {
    raw: Option<&'a str>,
    entries: OnceCell<Vec<(Cow<'a, str>, Cow<'a, str>)>>,
}

impl<'a> ParsedQuery<'a> {
    /// 创建惰性解析器：仅在首个 Query 谓词访问时解析整串。
    pub(crate) fn new(raw: Option<&'a str>) -> Self {
        Self {
            raw,
            entries: OnceCell::new(),
        }
    }

    /// 按键名匹配全部同名参数，任一值满足回调即返回 true（多值 OR 语义）。
    pub(crate) fn matches(&self, target_key: &str, check: &mut dyn FnMut(&str) -> bool) -> bool {
        let Some(raw) = self.raw.filter(|value| !value.is_empty()) else {
            return false;
        };
        let entries = self.entries.get_or_init(|| parse_query(raw));
        entries
            .iter()
            .any(|(key, value)| key == target_key && check(value.as_ref()))
    }

    /// 返回首个命中键名对应的参数值；未包含百分比编码时直接零拷贝借用原始查询串。
    pub(crate) fn first_value(&self, target_key: &str) -> Option<Cow<'a, str>> {
        let raw = self.raw.filter(|value| !value.is_empty())?;
        let entries = self.entries.get_or_init(|| parse_query(raw));
        entries
            .iter()
            .find(|(key, _)| key == target_key)
            .map(|(_, value)| value.clone())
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

/// 按需对 URL 片段执行百分比解码：若不包含 `%` 与 `+`，直接零拷贝借用返回，消除堆分配。
#[inline]
pub(crate) fn percent_decode_cow(raw: &str) -> Cow<'_, str> {
    if !raw.contains('%') && !raw.contains('+') {
        Cow::Borrowed(raw)
    } else {
        Cow::Owned(percent_decode(raw))
    }
}
