//! 静态资源 HTTP 语义纯函数：MIME、ETag/Last-Modified、条件请求、Range 与内容协商。
//!
//! # 设计原理（Why）
//! 将 HTTP 协议语义从文件 IO 与响应写回流程中剥离为无状态纯函数，便于独立单测覆盖
//! 边界输入（畸形 Range、带 q 值的 Accept-Encoding、弱/强 ETag 比较），并保持
//! 静态资源执行器主流程聚焦于路径安全与生命周期编排。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use http::header::{ACCEPT, ACCEPT_ENCODING, HeaderMap};

/// 请求头中的协商与条件校验字段快照。
///
/// 在进入异步响应写回前从请求头一次性提取为拥有型数据，避免后续可变借用 `Session` 时
/// 仍需持有请求头引用。
pub(crate) struct RequestNegotiation {
    pub(crate) if_none_match: Option<String>,
    pub(crate) if_modified_since: Option<String>,
    pub(crate) if_range: Option<String>,
    pub(crate) range: Option<String>,
    pub(crate) accept_encoding: Vec<String>,
    pub(crate) accept: Vec<String>,
}

impl RequestNegotiation {
    /// 从请求头快照提取协商所需字段。
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        let single = |name: http::HeaderName| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let all = |name: http::HeaderName| {
            headers
                .get_all(name)
                .iter()
                .filter_map(|value| value.to_str().ok().map(str::to_string))
                .collect::<Vec<_>>()
        };
        Self {
            if_none_match: single(http::header::IF_NONE_MATCH),
            if_modified_since: single(http::header::IF_MODIFIED_SINCE),
            if_range: single(http::header::IF_RANGE),
            range: single(http::header::RANGE),
            accept_encoding: all(ACCEPT_ENCODING),
            accept: all(ACCEPT),
        }
    }

    /// 判断客户端是否接受指定内容编码（考虑 q 值，显式 `q=0` 优先于通配符）。
    pub(crate) fn accepts_encoding(&self, token: &str) -> bool {
        let token_lower = token.to_ascii_lowercase();
        let mut explicit: Option<f32> = None;
        let mut wildcard: Option<f32> = None;
        for header in &self.accept_encoding {
            for item in header.split(',') {
                let (name, q) = parse_weighted_token(item);
                if name.is_empty() {
                    continue;
                }
                if name.eq_ignore_ascii_case(&token_lower) {
                    explicit = Some(q);
                } else if name == "*" {
                    wildcard = Some(q);
                }
            }
        }
        explicit.or(wildcard).is_some_and(|q| q > 0.0)
    }

    /// 判断客户端 `Accept` 是否**显式接受 HTML**（用于 SPA fallback 判定）。
    ///
    /// # 设计原理（Why）
    /// 只认 `text/html` / `application/xhtml+xml`，不把 `*/*` 或 `text/*` 通配视为接受 HTML：
    /// 浏览器加载缺失的 `.js` / `.css` 时通常发送 `Accept: */*` 或
    /// `Accept: text/css,*/*;q=0.1`，若把通配符当作 HTML 接受会导致 SPA 站点把缺失资源
    /// 错误回退为 `200 index.html`，污染脚本/样式缓存并掩盖部署缺文件。
    pub(crate) fn accepts_html(&self) -> bool {
        let mut quality: Option<f32> = None;
        for header in &self.accept {
            for item in header.split(',') {
                let (name, q) = parse_weighted_token(item);
                if matches!(name.as_str(), "text/html" | "application/xhtml+xml") {
                    quality = Some(quality.map_or(q, |current| current.max(q)));
                }
            }
        }
        quality.is_some_and(|q| q > 0.0)
    }
}

/// 解析 `token;q=0.8` 形式的单个条目，返回小写 token 与归一化权重（非法 q 视为 0）。
fn parse_weighted_token(raw: &str) -> (String, f32) {
    let mut parts = raw.split(';');
    let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let mut q = 1.0f32;
    for param in parts {
        let param = param.trim();
        if let Some(value) = param
            .strip_prefix("q=")
            .or_else(|| param.strip_prefix("Q="))
        {
            q = value.trim().parse::<f32>().unwrap_or(0.0).clamp(0.0, 1.0);
        }
    }
    (name, q)
}

/// 文件校验器（ETag 与 Last-Modified）。
pub(crate) struct FileValidators {
    pub(crate) etag: String,
    pub(crate) last_modified: Option<String>,
    pub(crate) mtime_secs: Option<u64>,
}

impl FileValidators {
    /// 基于文件修改时间、字节大小与编码变体后缀构造校验器。
    ///
    /// ETag 采用与 nginx 相同的 `"mtime_hex-size_hex"` 低开销策略；预压缩变体追加
    /// `-<encoding>` 后缀以区分同一资源的不同编码表示。
    pub(crate) fn new(modified: Option<SystemTime>, size: u64, encoding_suffix: &str) -> Self {
        let mtime_secs = modified.and_then(|time| {
            time.duration_since(UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_secs())
        });
        let etag = format!(
            "\"{:x}-{:x}{}\"",
            mtime_secs.unwrap_or(0),
            size,
            encoding_suffix
        );
        let last_modified = modified.map(httpdate::fmt_http_date);
        Self {
            etag,
            last_modified,
            mtime_secs,
        }
    }
}

/// 按扩展名推导响应 Content-Type，文本类资源补充 `charset=utf-8`。
pub(crate) fn content_type_for(path: &Path) -> String {
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let essence = mime.essence_str();
    if is_textual_mime(essence) {
        format!("{essence}; charset=utf-8")
    } else {
        essence.to_string()
    }
}

/// 判断 MIME 本质类型是否为需要显式 UTF-8 字符集的文本类资源。
fn is_textual_mime(essence: &str) -> bool {
    essence.starts_with("text/")
        || matches!(
            essence,
            "application/javascript"
                | "application/x-javascript"
                | "application/json"
                | "application/xml"
                | "application/manifest+json"
                | "image/svg+xml"
        )
}

/// 评估条件请求（If-None-Match 优先，其次 If-Modified-Since）是否可返回 304。
pub(crate) fn is_not_modified(
    negotiation: &RequestNegotiation,
    validators: &FileValidators,
) -> bool {
    if let Some(header) = negotiation.if_none_match.as_deref() {
        return if_none_match_matches(header, &validators.etag);
    }
    if let Some(header) = negotiation.if_modified_since.as_deref() {
        return if_modified_since_not_modified(header, validators.mtime_secs);
    }
    false
}

/// 按弱比较语义评估 `If-None-Match` 是否命中当前 ETag（支持 `*` 与逗号列表）。
pub(crate) fn if_none_match_matches(header_value: &str, current_etag: &str) -> bool {
    let current = strip_weak_prefix(current_etag.trim());
    header_value.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || strip_weak_prefix(candidate) == current
    })
}

/// 去掉 ETag 的弱校验前缀 `W/`。
fn strip_weak_prefix(tag: &str) -> &str {
    tag.strip_prefix("W/").unwrap_or(tag)
}

/// 评估 `If-Modified-Since`：文件修改时间按秒截断后不大于该时间即视为未修改。
fn if_modified_since_not_modified(header_value: &str, mtime_secs: Option<u64>) -> bool {
    let Some(mtime_secs) = mtime_secs else {
        return false;
    };
    let Ok(since) = httpdate::parse_http_date(header_value.trim()) else {
        return false;
    };
    let Ok(duration) = since.duration_since(UNIX_EPOCH) else {
        return false;
    };
    mtime_secs <= duration.as_secs()
}

/// Range 请求求值结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RangeDecision {
    /// 忽略 Range 或请求完整资源（返回 200）。
    Full,
    /// 返回单个字节区间 `[start, end]`（闭区间，状态码 206）。
    Partial { start: u64, end: u64 },
    /// Range 无法满足（返回 416）。
    Unsatisfiable,
}

/// 评估 `Range` 与 `If-Range` 请求头，仅支持单区间字节范围。
///
/// # 设计原理（Why）
/// 多区间 `multipart/byteranges` 在静态资源场景收益有限但实现与缓存复杂度高，
/// 按 RFC 允许的策略忽略多区间并返回完整 200，避免引入额外响应体拼装状态机。
pub(crate) fn evaluate_range(
    range_header: Option<&str>,
    if_range: Option<&str>,
    validators: &FileValidators,
    total_len: u64,
) -> RangeDecision {
    let Some(range_header) = range_header else {
        return RangeDecision::Full;
    };
    if let Some(if_range) = if_range
        && !if_range_matches(if_range, validators)
    {
        return RangeDecision::Full;
    }
    parse_range_spec(range_header, total_len)
}

/// 校验 `If-Range` 是否与当前文件校验器匹配（要求强校验，不匹配则忽略 Range 返回 200）。
fn if_range_matches(if_range: &str, validators: &FileValidators) -> bool {
    let value = if_range.trim();
    if value.starts_with("W/") {
        return false;
    }
    if value == validators.etag {
        return true;
    }
    if let Some(last_modified) = validators.last_modified.as_deref()
        && value == last_modified
    {
        return true;
    }
    if let (Some(mtime_secs), Ok(date)) = (validators.mtime_secs, httpdate::parse_http_date(value))
        && let Ok(duration) = date.duration_since(UNIX_EPOCH)
    {
        return duration.as_secs() == mtime_secs;
    }
    false
}

/// 解析单区间 `bytes=start-end` / `bytes=start-` / `bytes=-suffix`。
fn parse_range_spec(spec: &str, len: u64) -> RangeDecision {
    let trimmed = spec.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("bytes=") {
        return RangeDecision::Full;
    }
    let value = &trimmed[6..];
    if value.contains(',') {
        return RangeDecision::Full;
    }
    let Some((start_part, end_part)) = value.split_once('-') else {
        return RangeDecision::Full;
    };
    let start_part = start_part.trim();
    let end_part = end_part.trim();
    if start_part.is_empty() {
        let Ok(suffix) = end_part.parse::<u64>() else {
            return RangeDecision::Full;
        };
        if suffix == 0 || len == 0 {
            return RangeDecision::Unsatisfiable;
        }
        let start = len.saturating_sub(suffix);
        return RangeDecision::Partial {
            start,
            end: len - 1,
        };
    }
    let Ok(start) = start_part.parse::<u64>() else {
        return RangeDecision::Full;
    };
    if start >= len {
        return RangeDecision::Unsatisfiable;
    }
    let end = if end_part.is_empty() {
        len - 1
    } else {
        match end_part.parse::<u64>() {
            Ok(end) => end.min(len - 1),
            Err(_) => return RangeDecision::Full,
        }
    };
    if end < start {
        return RangeDecision::Unsatisfiable;
    }
    RangeDecision::Partial { start, end }
}

/// 判断未命中的请求是否允许回退到 SPA index 文件。
///
/// 仅当路径末段不含扩展名，或客户端 `Accept` 明确接受 HTML 时回退，
/// 避免缺失的 `.js` 等静态资源被错误返回 200 index.html。
pub(crate) fn spa_fallback_allowed(decoded_path: &str, negotiation: &RequestNegotiation) -> bool {
    let last_segment = decoded_path.rsplit('/').next().unwrap_or("");
    !last_segment.contains('.') || negotiation.accepts_html()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn negotiation_with(accept_encoding: Option<&str>, accept: Option<&str>) -> RequestNegotiation {
        let mut headers = HeaderMap::new();
        if let Some(value) = accept_encoding {
            headers.insert(ACCEPT_ENCODING, value.parse().unwrap());
        }
        if let Some(value) = accept {
            headers.insert(ACCEPT, value.parse().unwrap());
        }
        RequestNegotiation::from_headers(&headers)
    }

    #[test]
    fn accepts_encoding_respects_q_and_wildcard() {
        let n = negotiation_with(Some("gzip, br;q=0.8"), None);
        assert!(n.accepts_encoding("gzip"));
        assert!(n.accepts_encoding("br"));
        assert!(!n.accepts_encoding("zstd"));

        let n = negotiation_with(Some("gzip;q=0, *;q=0.5"), None);
        assert!(!n.accepts_encoding("gzip"), "显式 q=0 必须覆盖通配符");
        assert!(n.accepts_encoding("br"));

        let n = negotiation_with(None, None);
        assert!(!n.accepts_encoding("gzip"));
        assert!(!n.accepts_html());
    }

    #[test]
    fn accepts_html_requires_explicit_html_media_type() {
        assert!(negotiation_with(None, Some("text/html,application/xhtml+xml")).accepts_html());
        assert!(negotiation_with(None, Some("application/xhtml+xml")).accepts_html());
        assert!(negotiation_with(None, Some("text/html;q=0.8, */*;q=0.5")).accepts_html());
        assert!(
            !negotiation_with(None, Some("*/*")).accepts_html(),
            "脚本/图片等通用通配 Accept 不得触发 HTML 回退"
        );
        assert!(
            !negotiation_with(None, Some("text/css,*/*;q=0.1")).accepts_html(),
            "浏览器加载 CSS 的 Accept 不得触发 HTML 回退"
        );
        assert!(!negotiation_with(None, Some("text/*")).accepts_html());
        assert!(!negotiation_with(None, Some("text/html;q=0")).accepts_html());
    }

    #[test]
    fn etag_and_conditional_evaluation() {
        let modified = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let validators = FileValidators::new(Some(modified), 1234, "");
        assert_eq!(validators.etag, "\"6553f100-4d2\"");
        assert!(if_none_match_matches(&validators.etag, &validators.etag));
        assert!(
            if_none_match_matches(&format!("W/{}", validators.etag), &validators.etag),
            "If-None-Match 使用弱比较"
        );
        assert!(if_none_match_matches("*", &validators.etag));
        assert!(!if_none_match_matches("\"other\"", &validators.etag));

        let lm = validators.last_modified.as_deref().unwrap();
        assert!(if_modified_since_not_modified(lm, validators.mtime_secs));
        assert!(!if_modified_since_not_modified(
            "not-a-date",
            validators.mtime_secs
        ));
    }

    #[test]
    fn range_parsing_variants() {
        assert_eq!(
            parse_range_spec("bytes=0-9", 100),
            RangeDecision::Partial { start: 0, end: 9 }
        );
        assert_eq!(
            parse_range_spec("bytes=10-", 100),
            RangeDecision::Partial { start: 10, end: 99 }
        );
        assert_eq!(
            parse_range_spec("bytes=90-999", 100),
            RangeDecision::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            parse_range_spec("bytes=-10", 100),
            RangeDecision::Partial { start: 90, end: 99 }
        );
        assert_eq!(
            parse_range_spec("bytes=-200", 100),
            RangeDecision::Partial { start: 0, end: 99 }
        );
        assert_eq!(
            parse_range_spec("bytes=100-", 100),
            RangeDecision::Unsatisfiable
        );
        assert_eq!(
            parse_range_spec("bytes=5-1", 100),
            RangeDecision::Unsatisfiable
        );
        assert_eq!(parse_range_spec("bytes=0-1,3-4", 100), RangeDecision::Full);
        assert_eq!(parse_range_spec("items=0-1", 100), RangeDecision::Full);
        assert_eq!(
            parse_range_spec("bytes=-0", 100),
            RangeDecision::Unsatisfiable
        );
        assert_eq!(
            parse_range_spec("bytes=0-", 0),
            RangeDecision::Unsatisfiable
        );
    }

    #[test]
    fn if_range_mismatch_falls_back_to_full() {
        let modified = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let validators = FileValidators::new(Some(modified), 100, "");
        assert_eq!(
            evaluate_range(Some("bytes=0-1"), Some("\"other\""), &validators, 100),
            RangeDecision::Full
        );
        assert_eq!(
            evaluate_range(Some("bytes=0-1"), Some(&validators.etag), &validators, 100),
            RangeDecision::Partial { start: 0, end: 1 }
        );
    }

    #[test]
    fn mime_charset_and_spa_predicate() {
        assert_eq!(
            content_type_for(Path::new("a.html")),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            content_type_for(Path::new("a.js")),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(content_type_for(Path::new("a.png")), "image/png");

        let no_accept = negotiation_with(None, None);
        assert!(spa_fallback_allowed("/", &no_accept));
        assert!(spa_fallback_allowed("/users/profile", &no_accept));
        assert!(!spa_fallback_allowed("/assets/app.js", &no_accept));
        let html_accept = negotiation_with(None, Some("text/html"));
        assert!(spa_fallback_allowed("/assets/unknown.js", &html_accept));
    }
}
