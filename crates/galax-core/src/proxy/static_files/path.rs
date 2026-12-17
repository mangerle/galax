//! 静态资源请求路径解析与客户端重定向地址构造。

use galax_model::url_util::percent_decode_preserving_plus;

/// 解析并校验后的请求路径信息。
pub(super) struct ParsedRequestPath {
    /// 客户端可见原始请求路径（路由内部改写前，用于尾斜杠重定向 Location 与日志）
    pub(super) raw_path: String,
    /// 原始查询串（重定向时保留）。
    pub(super) query: Option<String>,
    /// percent-decode 后的路径（用于 SPA 回退判定与隐藏路径校验）。
    pub(super) decoded: String,
    /// 去除前导斜杠后的相对路径（用于 Cache-Control 前缀匹配）。
    pub(super) relative: String,
    /// 路径分段（已通过 `..`、隐藏文件等安全校验）。
    pub(super) segments: Vec<String>,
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
/// `resolve_path` 为经路由改写/alias 裁剪后用于查找文件的路径；`client_path` 为客户端
/// 原始可见路径，用于生成目录尾斜杠 301 Location，避免 alias 挂载时把内部路径泄漏给浏览器。
pub(super) fn parse_request_path(
    resolve_path: &str,
    client_path: String,
    query: Option<String>,
) -> PathParseOutcome {
    let decoded = percent_decode_preserving_plus(resolve_path);
    if decoded.contains('\0') || decoded.contains('\\') {
        return PathParseOutcome::NotFound;
    }
    let mut segments = Vec::new();
    for segment in decoded.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." || segment.starts_with('.') {
            return PathParseOutcome::NotFound;
        }
        segments.push(segment.to_string());
    }
    let relative = decoded.trim_start_matches('/').to_string();
    let ends_with_slash = decoded.ends_with('/');
    PathParseOutcome::Valid(ParsedRequestPath {
        raw_path: client_path,
        query,
        decoded,
        relative,
        segments,
        ends_with_slash,
    })
}

/// 构造目录重定向地址：补齐尾斜杠并保留查询串。
pub(super) fn build_redirect_location(raw_path: &str, query: Option<&str>) -> String {
    let mut location = String::with_capacity(raw_path.len() + 1);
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
