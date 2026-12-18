//! 静态资源 HTTP 语义纯函数：MIME、ETag/Last-Modified、条件请求、Range 与内容协商。
//!
//! # 设计原理（Why）
//! 将 HTTP 协议语义从文件 IO 与响应写回流程中剥离为无状态纯函数，便于独立单测覆盖
//! 边界输入（畸形 Range、带 q 值的 Accept-Encoding、弱/强 ETag 比较）。
//! 热路径直接针对 `&HeaderMap` 借用执行零堆分配扫描，避免每请求提前克隆请求头。

use std::fmt::Write as _;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use galax_model::PrecompressedEncoding;
use http::HeaderValue;
use http::header::{
    ACCEPT, ACCEPT_ENCODING, HeaderMap, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, RANGE,
};

/// 最多支持的预压缩编码数量（Br / Gzip）。
pub(crate) const MAX_PRECOMPRESSED_ENCODINGS: usize = 2;

/// 栈上预筛选后的请求协商提示（用于传入阻塞文件解析线程，零堆分配）。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NegotiationHints {
    /// 按站点声明顺序筛选出的客户端可接受预压缩编码，有效长度由 `encoding_len` 控制。
    encodings: [Option<PrecompressedEncoding>; MAX_PRECOMPRESSED_ENCODINGS],
    encoding_len: usize,
    /// 客户端 `Accept` 是否显式接受 HTML（用于带扩展名路径的 SPA 回退判定）。
    pub(crate) accepts_html: bool,
    /// 是否跳过小文件体预读（HEAD、条件请求或 Range 请求时为 `true`，避免多余读盘）。
    pub(crate) skip_body_preload: bool,
}

impl NegotiationHints {
    /// 从请求头快照提取预压缩编码列表、HTML 接受标志与预读判定（零堆分配）。
    pub(crate) fn from_headers_for_method(
        headers: &HeaderMap,
        configured_encodings: &[PrecompressedEncoding],
        spa_fallback: bool,
        is_head: bool,
    ) -> Self {
        let mut hints = Self::from_headers(headers, configured_encodings, spa_fallback);
        hints.skip_body_preload = is_head
            || headers.contains_key(IF_NONE_MATCH)
            || headers.contains_key(IF_MODIFIED_SINCE)
            || headers.contains_key(RANGE);
        hints
    }

    /// 从请求头快照提取预压缩编码列表与 HTML 接受标志（单次扫描、零堆分配）。
    pub(crate) fn from_headers(
        headers: &HeaderMap,
        configured_encodings: &[PrecompressedEncoding],
        spa_fallback: bool,
    ) -> Self {
        let mut hints = Self::default();
        if !configured_encodings.is_empty() && headers.contains_key(ACCEPT_ENCODING) {
            let mut explicit = [None::<f32>; MAX_PRECOMPRESSED_ENCODINGS];
            let mut wildcard = None::<f32>;
            for header in headers.get_all(ACCEPT_ENCODING) {
                let Ok(header_str) = header.to_str() else {
                    continue;
                };
                for item in header_str.split(',') {
                    let (name, q) = parse_weighted_token(item);
                    if name.is_empty() {
                        continue;
                    }
                    if name == "*" {
                        wildcard = Some(q);
                        continue;
                    }
                    for (index, encoding) in configured_encodings
                        .iter()
                        .take(MAX_PRECOMPRESSED_ENCODINGS)
                        .enumerate()
                    {
                        if name.eq_ignore_ascii_case(encoding.http_token()) {
                            explicit[index] = Some(q);
                        }
                    }
                }
            }
            for (index, &encoding) in configured_encodings
                .iter()
                .take(MAX_PRECOMPRESSED_ENCODINGS)
                .enumerate()
            {
                if explicit[index].or(wildcard).is_some_and(|q| q > 0.0) {
                    hints.encodings[hints.encoding_len] = Some(encoding);
                    hints.encoding_len += 1;
                }
            }
        }
        if spa_fallback && headers.contains_key(ACCEPT) {
            hints.accepts_html = accepts_html_headers(headers);
        }
        hints
    }

    /// 是否存在任意客户端可接受的预压缩编码。
    #[inline]
    pub(crate) fn has_accepted_encodings(&self) -> bool {
        self.encoding_len > 0
    }

    /// 返回按站点声明顺序排列且客户端可接受的预压缩编码切片。
    #[inline]
    pub(crate) fn accepted_encodings(&self) -> impl Iterator<Item = PrecompressedEncoding> + '_ {
        self.encodings[..self.encoding_len]
            .iter()
            .flatten()
            .copied()
    }
}

/// 判断请求路径是否允许触发 SPA `index` 回退（仅无扩展名末段或显式接受 HTML）。
#[inline]
pub(crate) fn spa_fallback_allowed_with_hints(
    decoded_path: &str,
    hints: &NegotiationHints,
) -> bool {
    let last_segment = decoded_path.rsplit('/').next().unwrap_or("");
    !last_segment.contains('.') || hints.accepts_html
}

/// 判断客户端 `Accept` 是否**显式接受 HTML**（不将 `*/*` 或 `text/*` 视为接受 HTML）。
pub(crate) fn accepts_html_headers(headers: &HeaderMap) -> bool {
    let mut quality: Option<f32> = None;
    for header in headers.get_all(ACCEPT) {
        let Ok(header_str) = header.to_str() else {
            continue;
        };
        for item in header_str.split(',') {
            let (name, q) = parse_weighted_token(item);
            if name.eq_ignore_ascii_case("text/html")
                || name.eq_ignore_ascii_case("application/xhtml+xml")
            {
                quality = Some(quality.map_or(q, |current| current.max(q)));
            }
        }
    }
    quality.is_some_and(|q| q > 0.0)
}

/// 解析 `token;q=0.8` 形式的单个条目，借用返回 token 切片与归一化权重（零堆分配）。
#[inline]
fn parse_weighted_token(raw: &str) -> (&str, f32) {
    let mut parts = raw.split(';');
    let name = parts.next().unwrap_or("").trim();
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
///
/// 校验头在构造阶段一次性解析为 [`HeaderValue`]，响应写回阶段直接克隆复用，
/// 避免每请求重复进行字符串格式化与响应头合法性解析。
pub(crate) struct FileValidators {
    etag: HeaderValue,
    last_modified: Option<HeaderValue>,
    mtime_secs: Option<u64>,
}

/// 校验器缓存键：仅包含影响 ETag 与 Last-Modified 输出的秒级修改时间、长度与编码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ValidatorCacheKey {
    mtime_secs: Option<u64>,
    size: u64,
    encoding: Option<PrecompressedEncoding>,
}

/// 预格式化的校验头结果，缓存命中时直接克隆 [`HeaderValue`] 避免重复格式化与合法性解析。
#[derive(Debug, Clone)]
struct CachedValidators {
    etag: HeaderValue,
    last_modified: Option<HeaderValue>,
}

/// 全局校验器缓存：静态资源同一文件的大量请求共享毫秒级格式化结果，并限制条目上限
/// 防止长尾文件导致内存无界增长；[`SystemTime`] 秒级相同的修改时间可安全复用。
fn validator_cache() -> &'static mini_moka::sync::Cache<ValidatorCacheKey, CachedValidators> {
    static CACHE: OnceLock<mini_moka::sync::Cache<ValidatorCacheKey, CachedValidators>> =
        OnceLock::new();
    CACHE.get_or_init(|| {
        mini_moka::sync::Cache::builder()
            .max_capacity(4_096)
            .build()
    })
}

/// 格式化 ETag 与 Last-Modified 响应头值；仅缓存未命中或纪元前时间才会调用。
fn format_validators(
    modified: Option<SystemTime>,
    mtime_secs: Option<u64>,
    size: u64,
    encoding: Option<PrecompressedEncoding>,
) -> (HeaderValue, Option<HeaderValue>) {
    let mut etag_text = String::with_capacity(44);
    let _ = match encoding {
        Some(enc) => write!(
            etag_text,
            "\"{:x}-{:x}-{}\"",
            mtime_secs.unwrap_or(0),
            size,
            enc.http_token()
        ),
        None => write!(etag_text, "\"{:x}-{:x}\"", mtime_secs.unwrap_or(0), size),
    };
    // ETag 全为十六进制 ASCII，解析失败仅可能是实现不变量被破坏；回退空强 ETag 保持响应可用。
    let etag =
        HeaderValue::from_str(&etag_text).unwrap_or_else(|_| HeaderValue::from_static("\"\""));
    let last_modified =
        modified.and_then(|time| HeaderValue::from_str(&httpdate::fmt_http_date(time)).ok());
    (etag, last_modified)
}

impl FileValidators {
    /// 基于文件修改时间、字节大小与可选编码变体构造校验器。
    ///
    /// ETag 采用与 Nginx 相同的 `"mtime_hex-size_hex"` 低开销策略；预压缩变体追加
    /// `-<encoding>` 后缀以区分同一资源的不同编码表示（单次格式化，无多余后缀分配）。
    pub(crate) fn new(
        modified: Option<SystemTime>,
        size: u64,
        encoding: Option<PrecompressedEncoding>,
    ) -> Self {
        let mtime_secs = modified.and_then(|time| {
            time.duration_since(UNIX_EPOCH)
                .ok()
                .map(|duration| duration.as_secs())
        });
        // 早于 Unix 纪元的时间无法映射为秒数，极罕见，直接走无缓存格式化以免缓存键冲突。
        if modified.is_some() && mtime_secs.is_none() {
            let (etag, last_modified) = format_validators(modified, mtime_secs, size, encoding);
            return Self {
                etag,
                last_modified,
                mtime_secs,
            };
        }
        let key = ValidatorCacheKey {
            mtime_secs,
            size,
            encoding,
        };
        if let Some(cached) = validator_cache().get(&key) {
            return Self {
                etag: cached.etag.clone(),
                last_modified: cached.last_modified.clone(),
                mtime_secs,
            };
        }
        let (etag, last_modified) = format_validators(modified, mtime_secs, size, encoding);
        validator_cache().insert(
            key,
            CachedValidators {
                etag: etag.clone(),
                last_modified: last_modified.clone(),
            },
        );
        Self {
            etag,
            last_modified,
            mtime_secs,
        }
    }

    /// 返回预解析的 ETag 响应头值。
    pub(crate) fn etag(&self) -> &HeaderValue {
        &self.etag
    }

    /// 返回预解析的 Last-Modified 响应头值（文件修改时间不可用时为 `None`）。
    pub(crate) fn last_modified(&self) -> Option<&HeaderValue> {
        self.last_modified.as_ref()
    }
}

/// 按扩展名推导响应 `Content-Type` 的 [`HeaderValue`]，常见静态类型零堆分配直接返回静态值。
pub(crate) fn content_type_header(path: &Path) -> HeaderValue {
    if let Some(ext) = path.extension().and_then(|ext| ext.to_str())
        && let Some(static_val) = common_static_content_type(ext)
    {
        return HeaderValue::from_static(static_val);
    }
    let fallback = content_type_for(path);
    HeaderValue::from_str(&fallback)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

/// 常见前端静态资源扩展名的零分配静态 `Content-Type` 查找表（含文本类 UTF-8 声明）。
fn common_static_content_type(ext: &str) -> Option<&'static str> {
    if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
        Some("text/html; charset=utf-8")
    } else if ext.eq_ignore_ascii_case("js") || ext.eq_ignore_ascii_case("mjs") {
        Some("text/javascript; charset=utf-8")
    } else if ext.eq_ignore_ascii_case("css") {
        Some("text/css; charset=utf-8")
    } else if ext.eq_ignore_ascii_case("json") {
        Some("application/json; charset=utf-8")
    } else if ext.eq_ignore_ascii_case("svg") {
        Some("image/svg+xml; charset=utf-8")
    } else if ext.eq_ignore_ascii_case("txt") {
        Some("text/plain; charset=utf-8")
    } else if ext.eq_ignore_ascii_case("png") {
        Some("image/png")
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        Some("image/jpeg")
    } else if ext.eq_ignore_ascii_case("webp") {
        Some("image/webp")
    } else if ext.eq_ignore_ascii_case("woff2") {
        Some("font/woff2")
    } else if ext.eq_ignore_ascii_case("wasm") {
        Some("application/wasm")
    } else if ext.eq_ignore_ascii_case("ico") {
        Some("image/x-icon")
    } else {
        None
    }
}

/// 按扩展名推导响应 Content-Type 字符串，文本类资源补充 `charset=utf-8`。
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

/// 直接基于请求头评估条件请求（If-None-Match 优先，其次 If-Modified-Since）是否可返回 304。
pub(crate) fn is_not_modified_headers(headers: &HeaderMap, validators: &FileValidators) -> bool {
    if let Some(header) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        return if_none_match_matches(header, validators.etag());
    }
    if let Some(header) = headers.get(IF_MODIFIED_SINCE).and_then(|v| v.to_str().ok()) {
        return if_modified_since_not_modified(header, validators.mtime_secs);
    }
    false
}

/// 按弱比较语义评估 `If-None-Match` 是否命中当前 ETag（支持 `*` 与逗号列表）。
pub(crate) fn if_none_match_matches(header_value: &str, current_etag: &HeaderValue) -> bool {
    let current_bytes = current_etag.as_bytes();
    let current = current_bytes.strip_prefix(b"W/").unwrap_or(current_bytes);
    header_value.split(',').any(|candidate| {
        let candidate = candidate.trim().as_bytes();
        candidate == b"*" || candidate.strip_prefix(b"W/").unwrap_or(candidate) == current
    })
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

/// 直接基于请求头评估 `Range` 与 `If-Range`，仅支持单区间字节范围。
pub(crate) fn evaluate_range_headers(
    headers: &HeaderMap,
    validators: &FileValidators,
    total_len: u64,
) -> RangeDecision {
    let range_header = headers.get(RANGE).and_then(|v| v.to_str().ok());
    let if_range = headers.get(IF_RANGE).and_then(|v| v.to_str().ok());
    evaluate_range(range_header, if_range, validators, total_len)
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
    if value.as_bytes() == validators.etag.as_bytes() {
        return true;
    }
    if let Some(last_modified) = validators.last_modified()
        && value.as_bytes() == last_modified.as_bytes()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(accept_encoding: Option<&str>, accept: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(value) = accept_encoding {
            headers.insert(ACCEPT_ENCODING, value.parse().unwrap());
        }
        if let Some(value) = accept {
            headers.insert(ACCEPT, value.parse().unwrap());
        }
        headers
    }

    #[test]
    fn accepts_encoding_respects_q_and_wildcard() {
        let configured = [PrecompressedEncoding::Gzip, PrecompressedEncoding::Br];
        let h = headers_with(Some("gzip, br;q=0.8"), None);
        let hints = NegotiationHints::from_headers(&h, &configured, false);
        assert_eq!(
            hints.accepted_encodings().collect::<Vec<_>>(),
            configured.to_vec(),
            "应按站点声明顺序返回客户端接受的编码"
        );

        let h = headers_with(Some("gzip;q=0, *;q=0.5"), None);
        let hints = NegotiationHints::from_headers(&h, &configured, false);
        assert_eq!(
            hints.accepted_encodings().collect::<Vec<_>>(),
            vec![PrecompressedEncoding::Br],
            "显式 q=0 必须覆盖通配符"
        );

        let h = headers_with(None, None);
        let hints = NegotiationHints::from_headers(&h, &configured, false);
        assert!(!hints.has_accepted_encodings());
        assert!(!accepts_html_headers(&h));
    }

    #[test]
    fn accepts_html_requires_explicit_html_media_type() {
        assert!(accepts_html_headers(&headers_with(
            None,
            Some("text/html,application/xhtml+xml")
        )));
        assert!(accepts_html_headers(&headers_with(
            None,
            Some("application/xhtml+xml")
        )));
        assert!(accepts_html_headers(&headers_with(
            None,
            Some("text/html;q=0.8, */*;q=0.5")
        )));
        assert!(
            !accepts_html_headers(&headers_with(None, Some("*/*"))),
            "脚本/图片等通用通配 Accept 不得触发 HTML 回退"
        );
        assert!(
            !accepts_html_headers(&headers_with(None, Some("text/css,*/*;q=0.1"))),
            "浏览器加载 CSS 的 Accept 不得触发 HTML 回退"
        );
        assert!(!accepts_html_headers(&headers_with(None, Some("text/*"))));
        assert!(!accepts_html_headers(&headers_with(
            None,
            Some("text/html;q=0")
        )));
    }

    #[test]
    fn etag_and_conditional_evaluation() {
        let modified = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let validators = FileValidators::new(Some(modified), 1234, None);
        assert_eq!(
            validators.etag().to_str().expect("ETag 头必合法"),
            "\"6553f100-4d2\""
        );
        let encoded_validators =
            FileValidators::new(Some(modified), 1234, Some(PrecompressedEncoding::Gzip));
        assert_eq!(
            encoded_validators.etag().to_str().expect("ETag 头必合法"),
            "\"6553f100-4d2-gzip\""
        );
        assert!(if_none_match_matches(
            validators.etag().to_str().expect("ETag 头必合法"),
            validators.etag()
        ));
        assert!(
            if_none_match_matches(
                &format!("W/{}", validators.etag().to_str().expect("ETag 头必合法")),
                validators.etag()
            ),
            "If-None-Match 使用弱比较"
        );
        assert!(if_none_match_matches("*", validators.etag()));
        assert!(!if_none_match_matches("\"other\"", validators.etag()));

        let lm = validators
            .last_modified()
            .and_then(|value| value.to_str().ok())
            .expect("Last-Modified 头必合法");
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
        let validators = FileValidators::new(Some(modified), 100, None);
        assert_eq!(
            evaluate_range(Some("bytes=0-1"), Some("\"other\""), &validators, 100),
            RangeDecision::Full
        );
        assert_eq!(
            evaluate_range(
                Some("bytes=0-1"),
                validators.etag().to_str().ok(),
                &validators,
                100,
            ),
            RangeDecision::Partial { start: 0, end: 1 }
        );
    }

    #[test]
    fn mime_charset_and_spa_predicate() {
        assert_eq!(
            content_type_header(Path::new("a.html"))
                .to_str()
                .expect("静态 MIME 头必合法"),
            "text/html; charset=utf-8"
        );
        assert_eq!(
            content_type_header(Path::new("a.js"))
                .to_str()
                .expect("静态 MIME 头必合法"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type_header(Path::new("a.png"))
                .to_str()
                .expect("静态 MIME 头必合法"),
            "image/png"
        );

        let no_accept = NegotiationHints::from_headers(&HeaderMap::new(), &[], true);
        assert!(spa_fallback_allowed_with_hints("/", &no_accept));
        assert!(spa_fallback_allowed_with_hints(
            "/users/profile",
            &no_accept
        ));
        assert!(!spa_fallback_allowed_with_hints(
            "/assets/app.js",
            &no_accept
        ));
        let html_accept =
            NegotiationHints::from_headers(&headers_with(None, Some("text/html")), &[], true);
        assert!(spa_fallback_allowed_with_hints(
            "/assets/unknown.js",
            &html_accept
        ));
    }
}
