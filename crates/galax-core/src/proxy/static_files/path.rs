//! 静态资源请求路径解析与客户端重定向地址构造。

use std::borrow::Cow;
use std::sync::Arc;

use galax_model::url_util::percent_decode_preserving_plus_cow;

/// 解析并校验后的请求路径信息。
pub(super) struct ParsedRequestPath {
    /// 客户端可见原始请求路径（用于目录尾斜杠 301 Location 与日志，避免泄漏内部裁剪）。
    pub(super) raw_path: Arc<str>,
    /// 原始查询串（重定向时保留）。
    pub(super) query: Option<Arc<str>>,
    /// percent-decode 后的内部解析路径；干净路径可与 `raw_path` 共享同一底层字符串。
    pub(super) decoded: Arc<str>,
    /// 请求路径是否以 `/` 结尾（目录 index 判定）。
    pub(super) ends_with_slash: bool,
}

/// 路径解析结果。
pub(super) enum PathParseOutcome {
    Valid(ParsedRequestPath),
    NotFound,
}

/// 解析内部解析路径并执行安全校验：拒绝空字节、反斜杠、点段与隐藏路径段。
///
/// `resolve_path` 为经 `alias` / `strip_prefix` / `strip_index` 映射后用于查找文件的路径；
/// `client_path` 为客户端原始可见路径，用于生成目录尾斜杠 301 Location。
pub(super) fn parse_request_path(
    resolve_path: &str,
    client_path: &str,
    query: Option<Arc<str>>,
) -> PathParseOutcome {
    let decoded_cow = percent_decode_preserving_plus_cow(resolve_path);
    let decoded = decoded_cow.as_ref();
    if decoded.contains('\0') || decoded.contains('\\') {
        return PathParseOutcome::NotFound;
    }
    for segment in decoded.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." || segment.starts_with('.') {
            return PathParseOutcome::NotFound;
        }
    }
    let ends_with_slash = decoded.ends_with('/');
    // 干净路径且未发生 alias/strip 改写时 raw_path 与 decoded 共享同一 Arc<str>，
    // 仅分配一次字符串；发生百分号解码或内部路径改写时才分别持有两个字符串。
    let raw_path: Arc<str> = Arc::from(client_path);
    let decoded_owned = match decoded_cow {
        Cow::Borrowed(value) if value == client_path => Arc::clone(&raw_path),
        Cow::Borrowed(value) => Arc::from(value),
        Cow::Owned(value) if value == client_path => Arc::clone(&raw_path),
        Cow::Owned(value) => Arc::from(value),
    };
    PathParseOutcome::Valid(ParsedRequestPath {
        raw_path,
        query,
        decoded: decoded_owned,
        ends_with_slash,
    })
}

/// 构造目录重定向地址：补齐尾斜杠并保留查询串。
pub(super) fn build_redirect_location(raw_path: &str, query: Option<&str>) -> String {
    let extra = usize::from(!raw_path.ends_with('/')) + query.map_or(0, |q| q.len() + 1);
    let mut location = String::with_capacity(raw_path.len() + extra);
    location.push_str(raw_path);
    if !location.ends_with('/') {
        location.push('/');
    }
    if let Some(query) = query {
        location.push('?');
        location.push_str(query);
    }
    location
}
