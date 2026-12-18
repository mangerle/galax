use crate::body_collector::BodyBufferCollector;
use crate::impls::strip_prefix_ignore_case;
use bytes::Bytes;
use jiff::Timestamp;
use jiff::fmt::{rfc2822, strtime};
use jiff::tz::Offset;
use mini_moka::sync::Cache;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::ResponseCacheKey;

/// 缓存条目
#[derive(Clone)]
pub struct CacheEntry {
    pub status: u16,
    pub headers: Arc<[(http::header::HeaderName, http::header::HeaderValue)]>,
    pub body: Bytes,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub created_at: Instant,
    pub ttl: Duration,
}

impl CacheEntry {
    /// 判断条目是否已超过自身 TTL；采用单调时钟饱和差值避免系统时间调整影响。
    pub(super) fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at) > self.ttl
    }
}

/// 确认上游响应可缓存后才按需构造的响应捕获状态。
pub(super) struct PendingCacheResponse {
    pub(super) status: u16,
    pub(super) headers: Arc<[(http::header::HeaderName, http::header::HeaderValue)]>,
    pub(super) etag: Option<String>,
    pub(super) last_modified: Option<String>,
    pub(super) ttl: Duration,
    pub(super) collector: BodyBufferCollector,
}

/// 待写入缓存的请求中间状态。
///
/// # 设计原理（Why）
/// MISS 阶段只记录极轻量的 `cache_key` 与认证标记，延迟到 `response_filter` 确认上游响应
/// 满足状态码、Vary 与 `Cache-Control` 约束后再构造 `PendingCacheResponse` 与
/// `BodyBufferCollector`，消除不可缓存响应（如 `no-store` / 4xx / 5xx）的无效分配与预算克隆。
pub(crate) struct PendingCacheState {
    pub(super) cache_key: ResponseCacheKey,
    pub(super) has_auth_header: bool,
    pub(super) response: Option<PendingCacheResponse>,
}

/// 默认响应缓存池上限 (512MB)
pub(super) const SHARED_CACHE_DEFAULT_BYTES: u64 = 512 * 1024 * 1024;
/// 默认响应缓存池最大条目数
pub(super) const SHARED_CACHE_DEFAULT_ENTRIES: usize = 10000;

/// 网关实例级共享响应缓存池。
///
/// 同一网关内的多个 ResponseCache 插件共享一个有界池，避免按路由重复分配容量；
/// 不同网关实例之间完全隔离，热更新时通过构建立即复用同一实例池。
#[derive(Clone)]
pub struct ResponseCachePool {
    cache: Cache<ResponseCacheKey, Arc<CacheEntry>>,
}

impl Default for ResponseCachePool {
    fn default() -> Self {
        Self::new(SHARED_CACHE_DEFAULT_BYTES, SHARED_CACHE_DEFAULT_ENTRIES)
    }
}

impl ResponseCachePool {
    /// 创建指定容量边界的实例级缓存池。
    pub fn new(max_memory_bytes: u64, max_entries: usize) -> Self {
        Self {
            cache: build_bounded_cache(max_memory_bytes, max_entries),
        }
    }

    /// 返回底层缓存句柄的克隆。
    pub fn cache(&self) -> Cache<ResponseCacheKey, Arc<CacheEntry>> {
        self.cache.clone()
    }
}

/// 扫描缓存并主动摘除已超过自身 TTL 的条目，避免过期条目长期占用容量与内存直到空闲淘汰。
pub(super) fn sweep_expired_entries(
    cache: &Cache<ResponseCacheKey, Arc<CacheEntry>>,
    now: Instant,
) {
    let expired_keys: Vec<ResponseCacheKey> = cache
        .iter()
        .filter(|entry| entry.value().is_expired(now))
        .map(|entry| entry.key().clone())
        .collect();
    for key in expired_keys {
        cache.invalidate(&key);
    }
}

pub(super) fn build_bounded_cache(
    max_mem: u64,
    max_entries: usize,
) -> Cache<ResponseCacheKey, Arc<CacheEntry>> {
    let effective_mem = max_mem.max(1);
    // 通过将单条目最低权重设为 ceil(effective_mem / max_entries)，
    // 使单一 max_capacity 同时强制满足内存上限与条目数上限。
    let min_entry_weight = if max_entries > 0 {
        effective_mem.div_ceil(max_entries as u64).max(1)
    } else {
        1
    };

    Cache::builder()
        .max_capacity(effective_mem)
        .time_to_idle(Duration::from_secs(86400))
        .weigher(move |_k, v: &Arc<CacheEntry>| {
            let headers_size: usize = v
                .headers
                .iter()
                .map(|(k, val)| k.as_str().len() + val.len() + 32)
                .sum();
            let est_bytes = (size_of::<CacheEntry>() + v.body.len() + headers_size) as u64;
            let weighted = est_bytes.max(min_entry_weight);
            u32::try_from(weighted).unwrap_or(u32::MAX).max(1)
        })
        .build()
}

/// 规范化 ETag 用于 If-None-Match 弱验证符比对 (RFC 7232 §3.2)
pub(super) fn normalize_etag_for_comparison(etag: &str) -> &str {
    let trimmed = etag.trim();
    trimmed.strip_prefix("W/").unwrap_or(trimmed).trim()
}

/// 判定 If-None-Match 是否命中 (支持 * 通配、弱验证符与逗号分割列表)
pub(super) fn matches_if_none_match(inm_header: &str, entity_etag: &str) -> bool {
    let clean_entity_etag = normalize_etag_for_comparison(entity_etag);
    for tag in inm_header.split(',') {
        let tag = tag.trim();
        if tag == "*" {
            return true;
        }
        if normalize_etag_for_comparison(tag) == clean_entity_etag {
            return true;
        }
    }
    false
}

/// 解析 HTTP-Date (RFC 7231 §7.1.1.1 / RFC 9110 §5.6.7)
fn parse_http_date(s: &str) -> Option<Timestamp> {
    static RFC2822_PARSER: rfc2822::DateTimeParser = rfc2822::DateTimeParser::new();

    let s = s.trim();
    if let Ok(ts) = RFC2822_PARSER.parse_timestamp(s) {
        return Some(ts);
    }
    if let Ok(tm) = strtime::parse("%A, %d-%b-%y %H:%M:%S GMT", s)
        && let Ok(dt) = tm.to_datetime()
        && let Ok(ts) = Offset::UTC.to_timestamp(dt)
    {
        return Some(ts);
    }
    strtime::parse("%a %b %e %H:%M:%S %Y", s)
        .ok()
        .and_then(|tm| tm.to_datetime().ok())
        .and_then(|dt| Offset::UTC.to_timestamp(dt).ok())
}

/// 判定 If-Modified-Since 是否未修改 (RFC 7232 §3.3: last_modified <= ims)
pub(super) fn is_not_modified_since(ims_str: &str, last_mod_str: &str) -> bool {
    if let (Some(ims), Some(last_mod)) = (parse_http_date(ims_str), parse_http_date(last_mod_str)) {
        last_mod <= ims
    } else {
        ims_str.trim() == last_mod_str.trim()
    }
}

/// 零堆分配判断 ASCII 字符串是否包含指定小写子串（忽略大小写）。
#[inline]
pub(super) fn contains_ascii_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    h.windows(n.len()).any(|win| win.eq_ignore_ascii_case(n))
}

/// 检查请求端 Cache-Control 是否包含强制刷新指令 (no-cache, no-store, max-age=0)
pub(super) fn should_bypass_cache(cc_header: &str) -> bool {
    for directive in cc_header.split(',') {
        let part = directive.trim();
        if part.eq_ignore_ascii_case("no-cache") || part.eq_ignore_ascii_case("no-store") {
            return true;
        }
        if let Some(val) = strip_prefix_ignore_case(part, "max-age=")
            && let Ok(secs) = val.trim().parse::<u64>()
            && secs == 0
        {
            return true;
        }
    }
    false
}

/// 解析上游 Cache-Control 确定 TTL 与是否允许缓存 (RFC 7234)
pub(super) fn parse_cache_control(cc_header: Option<&str>, default_ttl: u64) -> (bool, Duration) {
    let Some(cc) = cc_header else {
        return (true, Duration::from_secs(default_ttl));
    };

    // RFC 7234 §5.2.2.2 / §5.2.2.8: no-store、no-cache 或 private 禁止网关直接作为共享缓存复用
    if contains_ascii_ignore_case(cc, "no-store")
        || contains_ascii_ignore_case(cc, "no-cache")
        || contains_ascii_ignore_case(cc, "private")
    {
        return (false, Duration::ZERO);
    }

    // 优先解析 s-maxage (代理/网关专用 TTL)，其次解析 max-age
    let mut ttl_secs = default_ttl;
    for directive in cc.split(',') {
        let part = directive.trim();
        if let Some(val) = strip_prefix_ignore_case(part, "s-maxage=") {
            if let Ok(secs) = val.trim().parse::<u64>() {
                ttl_secs = secs;
                break;
            }
        } else if let Some(val) = strip_prefix_ignore_case(part, "max-age=")
            && let Ok(secs) = val.trim().parse::<u64>()
        {
            ttl_secs = secs;
        }
    }

    (true, Duration::from_secs(ttl_secs))
}
