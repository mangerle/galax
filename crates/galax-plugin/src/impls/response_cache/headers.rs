//! 响应缓存相关的 HTTP 头解析与过滤辅助（`Vary` / `Cache-Control` / 逐跳头）。

use std::borrow::Cow;

use http::HeaderMap;
use http::header::HeaderName;

pub(super) fn disallowed_vary(
    headers: &HeaderMap,
    configured_vary: &[HeaderName],
) -> Option<String> {
    headers
        .get_all(http::header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .find(|value| {
            !value.is_empty()
                && (*value == "*"
                    || !configured_vary
                        .iter()
                        .any(|header| header.as_str().eq_ignore_ascii_case(value)))
        })
        .map(str::to_ascii_lowercase)
}

/// 读取并合并所有 `Cache-Control` 头：最常见的单头场景直接零分配借用 `Cow::Borrowed`。
pub(super) fn joined_cache_control(headers: &HeaderMap) -> Option<Cow<'_, str>> {
    let mut iter = headers
        .get_all(http::header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok());
    let first = iter.next()?;
    let Some(second) = iter.next() else {
        return Some(Cow::Borrowed(first));
    };
    let mut joined = String::with_capacity(first.len() + second.len() + 2);
    joined.push_str(first);
    joined.push_str(", ");
    joined.push_str(second);
    for extra in iter {
        joined.push_str(", ");
        joined.push_str(extra);
    }
    Some(Cow::Owned(joined))
}

pub(super) fn is_hop_by_hop_cache_header(name: &str) -> bool {
    [
        "connection",
        "transfer-encoding",
        "upgrade",
        "set-cookie",
        "x-cache",
    ]
    .iter()
    .any(|candidate| name.eq_ignore_ascii_case(candidate))
}
