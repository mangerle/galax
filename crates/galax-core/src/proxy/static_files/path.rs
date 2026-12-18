//! 静态资源请求路径解析与客户端重定向地址构造。

use std::sync::Arc;

use galax_model::url_util::percent_decode_preserving_plus_cow;

/// 解析并校验后的请求路径信息。
pub(super) struct ParsedRequestPath {
    /// percent-decode 后的内部解析路径，仅在实际需要移动进阻塞线程池时分配。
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
/// 客户端原始可见路径与查询串由调用方在重定向或日志时直接从 `Session` 读取，避免热路径复制。
pub(super) fn parse_request_path(resolve_path: &str) -> PathParseOutcome {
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
    // 客户端原始路径与 Query 在需要重定向或错误日志时直接从 Session 读取，
    // 热路径仅保留解码后的内部路径这一份拥有型字符串。
    let decoded_owned: Arc<str> = Arc::from(decoded);
    PathParseOutcome::Valid(ParsedRequestPath {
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
