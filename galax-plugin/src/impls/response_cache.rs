use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginPhases};
use async_trait::async_trait;
use bytes::Bytes;
use mini_moka::sync::Cache;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn default_300() -> u64 {
    300
}

fn default_10000() -> usize {
    10000
}

fn default_1mb() -> usize {
    1024 * 1024 // 默认 1MB
}

fn default_512mb() -> u64 {
    512 * 1024 * 1024 // 默认 512MB
}

fn default_cacheable_status() -> Vec<u16> {
    vec![200]
}

fn default_cacheable_methods() -> Vec<String> {
    vec!["GET".to_string()]
}

fn default_true() -> bool {
    true
}

/// HTTP 响应缓存插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct ResponseCacheConfig {
    /// 默认缓存 TTL（秒），当上游未返回 Cache-Control 时使用
    #[serde(default = "default_300")]
    pub default_ttl_secs: u64,
    /// 最大缓存条目数，LRU 淘汰（已弃用，保留向后兼容）
    #[serde(default = "default_10000")]
    pub max_entries: usize,
    /// 响应缓存占用的最大内存上限（字节），默认 512MB
    #[serde(default = "default_512mb")]
    pub max_memory_bytes: u64,
    /// 单条缓存的最大响应体大小（字节），超过不缓存，默认 1MB
    #[serde(default = "default_1mb")]
    pub max_body_size: usize,
    /// 可缓存的状态码列表，默认 [200]
    #[serde(default = "default_cacheable_status")]
    pub cacheable_status: Vec<u16>,
    /// 可缓存的 HTTP 方法，默认 ["GET"]
    #[serde(default = "default_cacheable_methods")]
    pub cacheable_methods: Vec<String>,
    /// 缓存 Key 是否包含 Query 参数，默认 true
    #[serde(default = "default_true")]
    pub vary_query: bool,
    /// 参与生成缓存 Key 的请求头列表（不区分大小写，例如 ["X-User", "Accept-Language"]），默认空列表
    #[serde(default)]
    pub vary_headers: Vec<String>,
}

/// 缓存条目
#[derive(Clone)]
pub struct CacheEntry {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub created_at: Instant,
    pub ttl: Duration,
}

/// 待写入缓存的请求中间状态
struct PendingCacheState {
    cache_key: String,
    status: u16,
    headers: Vec<(String, String)>,
    etag: Option<String>,
    last_modified: Option<String>,
    ttl: Duration,
    body_buffer: Vec<u8>,
    max_body_size: usize,
    has_auth_header: bool,
    skip: bool,
}

/// 全局共享有界响应缓存池默认上限 (512MB)
const SHARED_CACHE_DEFAULT_BYTES: u64 = 512 * 1024 * 1024;

/// 全局共享响应缓存池，避免多路由各自独立分配 512MB 叠加导致 OOM，
/// 同时使热更新重建插件实例时已缓存响应不被瞬间清空而引发穿透雪崩。
static SHARED_RESPONSE_CACHE: std::sync::OnceLock<Cache<String, Arc<CacheEntry>>> =
    std::sync::OnceLock::new();

fn build_bounded_cache(max_mem: u64) -> Cache<String, Arc<CacheEntry>> {
    // 按条目实际字节数计算权重以施加内存硬限制 (RES-2), 并配置 24 小时无访问主动淘汰冷数据
    Cache::builder()
        .max_capacity(max_mem)
        .time_to_idle(Duration::from_secs(86400))
        .weigher(|_k, v: &Arc<CacheEntry>| {
            let headers_size: usize = v
                .headers
                .iter()
                .map(|(k, val)| k.len() + val.len() + 32)
                .sum();
            let est_bytes = size_of::<CacheEntry>() + v.body.len() + headers_size;
            u32::try_from(est_bytes).unwrap_or(u32::MAX).max(1)
        })
        .build()
}

fn shared_response_cache() -> &'static Cache<String, Arc<CacheEntry>> {
    SHARED_RESPONSE_CACHE.get_or_init(|| build_bounded_cache(SHARED_CACHE_DEFAULT_BYTES))
}

/// HTTP 响应缓存插件：对可缓存的请求在网关层缓存响应，短路返回以极大降低后端压力与延迟。
pub struct ResponseCachePlugin {
    cache: Cache<String, Arc<CacheEntry>>,
    /// 配置指纹命名空间前缀：在全局共享缓存池内隔离不同缓存策略，且热更新配置不变时自动复用旧缓存
    namespace: String,
    default_ttl_secs: u64,
    max_body_size: usize,
    cacheable_status: Vec<u16>,
    cacheable_methods: Vec<String>,
    vary_query: bool,
    vary_headers: Vec<String>,
}

impl ResponseCachePlugin {
    pub fn new(config: ResponseCacheConfig) -> anyhow::Result<Self> {
        let cache = if config.max_memory_bytes > 0
            && config.max_memory_bytes < SHARED_CACHE_DEFAULT_BYTES
        {
            build_bounded_cache(config.max_memory_bytes)
        } else {
            shared_response_cache().clone()
        };

        let cacheable_methods: Vec<String> = config
            .cacheable_methods
            .into_iter()
            .map(|m| m.to_uppercase())
            .collect();

        let vary_headers: Vec<String> = config
            .vary_headers
            .into_iter()
            .map(|h| h.trim().to_lowercase())
            .filter(|h| !h.is_empty())
            .collect();

        let namespace = format!(
            "{}:{}:{}:{:?}:{:?}:{:?}",
            config.default_ttl_secs,
            config.max_body_size,
            config.vary_query,
            config.cacheable_status,
            cacheable_methods,
            vary_headers
        );

        Ok(Self {
            cache,
            namespace,
            default_ttl_secs: config.default_ttl_secs,
            max_body_size: config.max_body_size,
            cacheable_status: config.cacheable_status,
            cacheable_methods,
            vary_query: config.vary_query,
            vary_headers,
        })
    }

    /// 规范化生成缓存 Key："{HOST}:{METHOD}:{PATH}[#{VARY_HEADERS}][?{SORTED_QUERY}]" (SEC-2 Host 隔离, 跨用户 Header 隔离)
    pub fn build_cache_key(
        &self,
        host: Option<&str>,
        method: &str,
        path: &str,
        query: Option<&str>,
        headers: Option<&http::HeaderMap>,
    ) -> String {
        let host_part = host.map(|h| h.to_ascii_lowercase()).unwrap_or_default();
        let method_upper = method.to_uppercase();

        let mut header_part = String::new();
        if !self.vary_headers.is_empty() {
            if let Some(hdrs) = headers {
                let mut pairs = Vec::new();
                for h_name in &self.vary_headers {
                    let vals: Vec<&str> = hdrs
                        .get_all(h_name.as_str())
                        .iter()
                        .filter_map(|v| v.to_str().ok())
                        .collect();
                    if !vals.is_empty() {
                        pairs.push(format!("{}={}", h_name, vals.join(",")));
                    }
                }
                if !pairs.is_empty() {
                    header_part = format!("#{}", pairs.join("&"));
                }
            }
        }

        let q = match query {
            Some(q) if self.vary_query && !q.is_empty() => q,
            _ => return format!("{}:{}:{}{}", host_part, method_upper, path, header_part),
        };
        let mut pairs: Vec<&str> = q.split('&').filter(|p| !p.is_empty()).collect();
        if pairs.is_empty() {
            return format!("{}:{}:{}{}", host_part, method_upper, path, header_part);
        }
        pairs.sort_unstable();
        let sorted_query = pairs.join("&");
        format!(
            "{}:{}:{}{}?{}",
            host_part, method_upper, path, header_part, sorted_query
        )
    }

    /// 解析上游 Cache-Control 确定 TTL 与是否允许缓存 (RFC 7234)
    fn parse_cache_control(cc_header: Option<&str>, default_ttl: u64) -> (bool, Duration) {
        let Some(cc) = cc_header else {
            return (true, Duration::from_secs(default_ttl));
        };

        let lower = cc.to_lowercase();
        // RFC 7234 §5.2.2.2 / §5.2.2.8: no-store、no-cache 或 private 禁止网关直接作为共享缓存复用
        if lower.contains("no-store") || lower.contains("no-cache") || lower.contains("private") {
            return (false, Duration::ZERO);
        }

        // 优先解析 s-maxage (代理/网关专用 TTL)，其次解析 max-age
        let mut ttl_secs = default_ttl;
        for directive in lower.split(',') {
            let part = directive.trim();
            if let Some(val) = part.strip_prefix("s-maxage=") {
                if let Ok(secs) = val.trim().parse::<u64>() {
                    ttl_secs = secs;
                    break;
                }
            } else if let Some(val) = part.strip_prefix("max-age=") {
                if let Ok(secs) = val.trim().parse::<u64>() {
                    ttl_secs = secs;
                }
            }
        }

        (true, Duration::from_secs(ttl_secs))
    }
}

/// 规范化 ETag 用于 If-None-Match 弱验证符比对 (RFC 7232 §3.2)
fn normalize_etag_for_comparison(etag: &str) -> &str {
    let trimmed = etag.trim();
    trimmed.strip_prefix("W/").unwrap_or(trimmed).trim()
}

/// 判定 If-None-Match 是否命中 (支持 * 通配、弱验证符与逗号分割列表)
fn matches_if_none_match(inm_header: &str, entity_etag: &str) -> bool {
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

/// 解析 HTTP-Date (RFC 7231 §7.1.1.1)
fn parse_http_date(s: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc2822(s.trim())
        .ok()
        .or_else(|| chrono::DateTime::parse_from_str(s.trim(), "%A, %d-%b-%y %H:%M:%S %Z").ok())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s.trim(), "%a %b %e %H:%M:%S %Y")
                .ok()
                .map(|ndt| ndt.and_utc().fixed_offset())
        })
}

/// 判定 If-Modified-Since 是否未修改 (RFC 7232 §3.3: last_modified <= ims)
fn is_not_modified_since(ims_str: &str, last_mod_str: &str) -> bool {
    if let (Some(ims), Some(last_mod)) = (parse_http_date(ims_str), parse_http_date(last_mod_str)) {
        last_mod <= ims
    } else {
        ims_str.trim() == last_mod_str.trim()
    }
}

/// 检查请求端 Cache-Control 是否包含强制刷新指令 (no-cache, no-store, max-age=0)
fn should_bypass_cache(cc_header: &str) -> bool {
    for directive in cc_header.split(',') {
        let part = directive.trim().to_lowercase();
        if part == "no-cache" || part == "no-store" {
            return true;
        }
        if let Some(val) = part.strip_prefix("max-age=") {
            if let Ok(secs) = val.trim().parse::<u64>() {
                if secs == 0 {
                    return true;
                }
            }
        }
    }
    false
}

#[async_trait]
impl GatewayPlugin for ResponseCachePlugin {
    fn name(&self) -> &str {
        "ResponseCache"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
            | PluginPhases::RESPONSE_FILTER
            | PluginPhases::RESPONSE_BODY_FILTER
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let req_header = session.req_header();
        let method = req_header.method.as_str();

        // 1. 检查方法是否可缓存
        if !self.cacheable_methods.iter().any(|m| m == method) {
            return Ok(PluginAction::Continue);
        }

        // 2. 检查请求端缓存绕过指令 (Cache-Control: no-cache / no-store / max-age=0 / Pragma: no-cache)
        if let Some(cc) = req_header.headers.get(http::header::CACHE_CONTROL) {
            if let Ok(cc_str) = cc.to_str() {
                if should_bypass_cache(cc_str) {
                    return Ok(PluginAction::Continue);
                }
            }
        }
        if let Some(pragma) = req_header.headers.get(http::header::PRAGMA) {
            if let Ok(p_str) = pragma.to_str() {
                if p_str
                    .split(',')
                    .any(|part| part.trim().eq_ignore_ascii_case("no-cache"))
                {
                    return Ok(PluginAction::Continue);
                }
            }
        }

        // 3. 计算缓存 Key 并查询
        let host = req_header
            .headers
            .get(http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| req_header.uri.host());
        let path = req_header.uri.path();
        let query = req_header.uri.query();
        let raw_key = self.build_cache_key(host, method, path, query, Some(&req_header.headers));
        let cache_key = format!("[{}]{}", self.namespace, raw_key);
        let has_auth_header = req_header.headers.contains_key(http::header::AUTHORIZATION)
            || req_header.headers.contains_key(http::header::COOKIE)
            || ctx.has_auth_credentials
            || ctx.original_query.is_some();

        if let Some(entry) = self.cache.get(&cache_key) {
            let age_secs = entry.created_at.elapsed().as_secs();
            // 检查是否在 TTL 内
            if entry.created_at.elapsed() <= entry.ttl {
                // 3.0 RFC 7234 Section 3.2 鉴权缓存合规校验 (问题 3)
                // 若请求携带 Authorization / Cookie 头或已被鉴权插件处理，必须在 vary_headers 中显式隔离凭据维度，
                // 且缓存条目显式声明 public / s-maxage / must-revalidate 方可复用，防止跨用户私有缓存泄露
                let can_serve_auth = if has_auth_header {
                    let auth_in_vary = self.vary_headers.iter().any(|h| {
                        h.eq_ignore_ascii_case("authorization") || h.eq_ignore_ascii_case("cookie")
                    });
                    if !auth_in_vary {
                        false
                    } else {
                        let cc_header = entry
                            .headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case("cache-control"))
                            .map(|(_, v)| v.as_str())
                            .unwrap_or("");
                        let cc_lower = cc_header.to_lowercase();
                        cc_lower.contains("public")
                            || cc_lower.contains("s-maxage")
                            || cc_lower.contains("must-revalidate")
                    }
                } else {
                    true
                };

                if can_serve_auth {
                    log::debug!(
                        "ResponseCache: 命中缓存 Key [{}] (Age: {}s)",
                        cache_key,
                        age_secs
                    );

                    // 3.1 条件请求比对 (If-None-Match / If-Modified-Since)
                    if let Some(ref etag) = entry.etag {
                        if let Some(inm) = req_header.headers.get(http::header::IF_NONE_MATCH) {
                            if let Ok(inm_str) = inm.to_str() {
                                if matches_if_none_match(inm_str, etag) {
                                    let headers_vec = vec![
                                        ("ETag".to_string(), etag.clone()),
                                        ("Age".to_string(), age_secs.to_string()),
                                        ("X-Cache".to_string(), "HIT".to_string()),
                                    ];
                                    return Ok(PluginAction::ShortCircuit {
                                        status: 304,
                                        body: Bytes::new(),
                                        headers: Some(headers_vec),
                                        reason: Some(format!(
                                            "命中响应缓存 (ETag 条件验证 304, Key: {})",
                                            cache_key
                                        )),
                                    });
                                }
                            }
                        }
                    }

                    if let Some(ref last_mod) = entry.last_modified {
                        if let Some(ims) = req_header.headers.get(http::header::IF_MODIFIED_SINCE) {
                            if let Ok(ims_str) = ims.to_str() {
                                if is_not_modified_since(ims_str, last_mod) {
                                    let headers_vec = vec![
                                        ("Last-Modified".to_string(), last_mod.clone()),
                                        ("Age".to_string(), age_secs.to_string()),
                                        ("X-Cache".to_string(), "HIT".to_string()),
                                    ];
                                    return Ok(PluginAction::ShortCircuit {
                                        status: 304,
                                        body: Bytes::new(),
                                        headers: Some(headers_vec),
                                        reason: Some(format!(
                                            "命中响应缓存 (Last-Modified 条件验证 304, Key: {})",
                                            cache_key
                                        )),
                                    });
                                }
                            }
                        }
                    }

                    // 3.2 正常缓存命中返回(保留同名多值响应头，直接复用 Bytes 支持二进制数据)
                    let mut headers_vec = entry.headers.clone();
                    headers_vec.push(("Age".to_string(), age_secs.to_string()));
                    headers_vec.push(("X-Cache".to_string(), "HIT".to_string()));

                    return Ok(PluginAction::ShortCircuit {
                        status: entry.status,
                        body: entry.body.clone(),
                        headers: Some(headers_vec),
                        reason: Some(format!(
                            "命中响应缓存 (Key: {}, Age: {}s)",
                            cache_key, age_secs
                        )),
                    });
                }
            }
        }

        // 4. 未命中缓存，初始化待缓存元数据
        let state = PendingCacheState {
            cache_key,
            status: 200,
            headers: Vec::new(),
            etag: None,
            last_modified: None,
            ttl: Duration::from_secs(self.default_ttl_secs),
            body_buffer: Vec::new(),
            max_body_size: self.max_body_size,
            has_auth_header,
            skip: false,
        };
        ctx.set_state(state);

        Ok(PluginAction::Continue)
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        // 注入 X-Cache: MISS 响应头
        let _ = upstream_response.insert_header("X-Cache", "MISS");

        let status = upstream_response.status.as_u16();

        // 检查状态码是否允许缓存
        if !self.cacheable_status.contains(&status) {
            if let Some(state) = ctx.get_state_mut::<PendingCacheState>() {
                state.skip = true;
            }
            return Ok(());
        }

        // 检查响应是否包含 Set-Cookie (RFC 7234 Section 3: 包含 Set-Cookie 的私有响应严禁作为公共共享缓存存储)
        if upstream_response
            .headers
            .contains_key(http::header::SET_COOKIE)
        {
            if let Some(state) = ctx.get_state_mut::<PendingCacheState>() {
                state.skip = true;
            }
            return Ok(());
        }

        // 检查 Vary 头 (RFC 7234 Section 4.1):
        // 1. 获取所有 Vary 响应头 (get_all) 组合拆分解析
        // 2. 忽略空值（Vary: 视为无维度）
        // 3. 大小写不敏感比对: 若包含 * 或存在未在 self.vary_headers 中显式配置覆盖的 Header 名，
        //    则说明上游响应依赖网关未隔离的维度，执行 Fail-Closed (skip = true) 拒绝缓存该响应
        for v in upstream_response.headers.get_all(http::header::VARY) {
            if let Ok(v_str) = v.to_str() {
                for directive in v_str.split(',') {
                    let h = directive.trim().to_ascii_lowercase();
                    if h.is_empty() {
                        continue;
                    }
                    if h == "*" || !self.vary_headers.contains(&h) {
                        log::debug!(
                            "ResponseCache: 上游响应包含未在 vary_headers 中配置的 Vary 维度 [{}], 拒绝缓存 (Fail-Closed)",
                            h
                        );
                        if let Some(state) = ctx.get_state_mut::<PendingCacheState>() {
                            state.skip = true;
                        }
                        return Ok(());
                    }
                }
            }
        }

        // 解析多行 Cache-Control 头 (问题 7)
        let mut cc_parts = Vec::new();
        for v in upstream_response
            .headers
            .get_all(http::header::CACHE_CONTROL)
        {
            if let Ok(s) = v.to_str() {
                cc_parts.push(s);
            }
        }
        let cc_val = if cc_parts.is_empty() {
            None
        } else {
            Some(cc_parts.join(", "))
        };

        // 检查 Authorization / Cookie 缓存安全性 (RFC 7234 Section 3.2 / RFC 9111 Section 3.5)
        // 携带凭据的请求默认禁止写入共享缓存，除非在 vary_headers 中显式配置了凭据隔离，
        // 且上游响应明确声明了 public / s-maxage / must-revalidate，防止跨用户私有数据泄露。
        if let Some(state) = ctx.get_state_mut::<PendingCacheState>() {
            if state.has_auth_header {
                let auth_in_vary = self.vary_headers.iter().any(|h| {
                    h.eq_ignore_ascii_case("authorization") || h.eq_ignore_ascii_case("cookie")
                });
                if !auth_in_vary {
                    state.skip = true;
                    return Ok(());
                }
                let cc_lower = cc_val.as_deref().unwrap_or("").to_lowercase();
                if !cc_lower.contains("public")
                    && !cc_lower.contains("s-maxage")
                    && !cc_lower.contains("must-revalidate")
                {
                    state.skip = true;
                    return Ok(());
                }
            }
        }

        let (cacheable, ttl) = Self::parse_cache_control(cc_val.as_deref(), self.default_ttl_secs);
        if !cacheable || ttl.is_zero() {
            if let Some(state) = ctx.get_state_mut::<PendingCacheState>() {
                state.skip = true;
            }
            return Ok(());
        }

        // 提取 ETag 与 Last-Modified
        let etag = upstream_response
            .headers
            .get(http::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let last_modified = upstream_response
            .headers
            .get(http::header::LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        // 收集可缓存的响应头（过滤逐跳头、X-Cache 防污染及 Set-Cookie 防止会话劫持 SEC-2, 问题 6）
        let mut headers = Vec::new();
        for (name, val) in upstream_response.headers.iter() {
            let name_str = name.as_str();
            if name_str.eq_ignore_ascii_case("connection")
                || name_str.eq_ignore_ascii_case("transfer-encoding")
                || name_str.eq_ignore_ascii_case("upgrade")
                || name_str.eq_ignore_ascii_case("set-cookie")
                || name_str.eq_ignore_ascii_case("x-cache")
            {
                continue;
            }
            if let Ok(v_str) = val.to_str() {
                headers.push((name_str.to_string(), v_str.to_string()));
            }
        }

        if let Some(state) = ctx.get_state_mut::<PendingCacheState>() {
            state.status = status;
            state.headers = headers;
            state.etag = etag;
            state.last_modified = last_modified;
            state.ttl = ttl;
        }

        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state) = ctx.get_state_mut::<PendingCacheState>() else {
            return Ok(PluginAction::Continue);
        };

        if state.skip {
            return Ok(PluginAction::Continue);
        }

        if let Some(chunk) = body {
            if state.body_buffer.len().saturating_add(chunk.len()) > state.max_body_size {
                log::debug!("ResponseCache: 响应体超出 max_body_size, 放弃本次缓存写入");
                state.skip = true;
                // 立即释放缓冲容量，避免大响应体持续占用内存
                let _ = std::mem::take(&mut state.body_buffer);
                return Ok(PluginAction::Continue);
            }
            state.body_buffer.extend_from_slice(chunk);
        }

        if end_of_stream && !state.skip {
            let entry = CacheEntry {
                status: state.status,
                headers: state.headers.clone(),
                body: Bytes::from(std::mem::take(&mut state.body_buffer)),
                etag: state.etag.clone(),
                last_modified: state.last_modified.clone(),
                created_at: Instant::now(),
                ttl: state.ttl,
            };

            log::debug!(
                "ResponseCache: 成功存入缓存 Key [{}], 大小: {} 字节, TTL: {}s",
                state.cache_key,
                entry.body.len(),
                entry.ttl.as_secs()
            );

            self.cache.insert(state.cache_key.clone(), Arc::new(entry));
        }

        Ok(PluginAction::Continue)
    }
}

impl GatewayPluginWithConfig for ResponseCachePlugin {
    type Config = ResponseCacheConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(ResponseCachePlugin, "ResponseCache");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_response_cache_config_deserialization() {
        let json = serde_json::json!({
            "default_ttl_secs": 60,
            "max_entries": 5000,
            "max_memory_bytes": 104857600,
            "max_body_size": 524288,
            "cacheable_status": [200, 301],
            "cacheable_methods": ["GET", "HEAD"],
            "vary_query": true,
            "vary_headers": ["X-User", "Accept-Language"]
        });
        let config: ResponseCacheConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.default_ttl_secs, 60);
        assert_eq!(config.max_entries, 5000);
        assert_eq!(config.max_memory_bytes, 104857600);
        assert_eq!(config.max_body_size, 524288);
        assert_eq!(config.cacheable_status, vec![200, 301]);
        assert_eq!(config.cacheable_methods, vec!["GET", "HEAD"]);
        assert!(config.vary_query);
        assert_eq!(config.vary_headers, vec!["X-User", "Accept-Language"]);

        let plugin = ResponseCachePlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_cache_key_generation_and_sorting() {
        let config = ResponseCacheConfig {
            default_ttl_secs: 60,
            max_entries: 100,
            max_memory_bytes: 1024 * 1024,
            max_body_size: 1024,
            cacheable_status: vec![200],
            cacheable_methods: vec!["GET".to_string()],
            vary_query: true,
            vary_headers: vec![],
        };
        let plugin = ResponseCachePlugin::new(config).unwrap();

        let key1 = plugin.build_cache_key(
            Some("example.com"),
            "get",
            "/api/items",
            Some("page=1&limit=10"),
            None,
        );
        let key2 = plugin.build_cache_key(
            Some("example.com"),
            "GET",
            "/api/items",
            Some("limit=10&page=1"),
            None,
        );
        let key3 = plugin.build_cache_key(
            Some("other.com"),
            "GET",
            "/api/items",
            Some("limit=10&page=1"),
            None,
        );
        assert_eq!(key1, key2);
        assert_eq!(key1, "example.com:GET:/api/items?limit=10&page=1");
        assert_ne!(key1, key3);
    }

    #[test]
    fn test_cache_key_vary_headers() {
        let config = ResponseCacheConfig {
            default_ttl_secs: 60,
            max_entries: 100,
            max_memory_bytes: 1024 * 1024,
            max_body_size: 1024,
            cacheable_status: vec![200],
            cacheable_methods: vec!["GET".to_string()],
            vary_query: true,
            vary_headers: vec!["X-User".to_string(), "X-Tenant-Id".to_string()],
        };
        let plugin = ResponseCachePlugin::new(config).unwrap();

        let mut headers_alice = http::HeaderMap::new();
        headers_alice.insert("X-User", "alice".parse().unwrap());
        headers_alice.insert("X-Tenant-Id", "100".parse().unwrap());

        let mut headers_bob = http::HeaderMap::new();
        headers_bob.insert("X-User", "bob".parse().unwrap());
        headers_bob.insert("X-Tenant-Id", "100".parse().unwrap());

        let key_alice = plugin.build_cache_key(
            Some("example.com"),
            "GET",
            "/api/user/info",
            None,
            Some(&headers_alice),
        );
        let key_bob = plugin.build_cache_key(
            Some("example.com"),
            "GET",
            "/api/user/info",
            None,
            Some(&headers_bob),
        );
        let key_no_user =
            plugin.build_cache_key(Some("example.com"), "GET", "/api/user/info", None, None);

        assert_eq!(
            key_alice,
            "example.com:GET:/api/user/info#x-user=alice&x-tenant-id=100"
        );
        assert_eq!(
            key_bob,
            "example.com:GET:/api/user/info#x-user=bob&x-tenant-id=100"
        );
        assert_eq!(key_no_user, "example.com:GET:/api/user/info");
        assert_ne!(
            key_alice, key_bob,
            "不同用户 Header 必须生成不同的 Cache Key"
        );
    }

    #[test]
    fn test_parse_cache_control() {
        // no-store 不可缓存
        let (cacheable, _) = ResponseCachePlugin::parse_cache_control(Some("no-store"), 300);
        assert!(!cacheable);

        // private 不可缓存
        let (cacheable, _) =
            ResponseCachePlugin::parse_cache_control(Some("private, max-age=3600"), 300);
        assert!(!cacheable);

        // no-cache 不可直接复用缓存
        let (cacheable, _) =
            ResponseCachePlugin::parse_cache_control(Some("no-cache, max-age=3600"), 300);
        assert!(!cacheable);

        // max-age 正确解析
        let (cacheable, ttl) =
            ResponseCachePlugin::parse_cache_control(Some("public, max-age=120"), 300);
        assert!(cacheable);
        assert_eq!(ttl, Duration::from_secs(120));

        // s-maxage 优先解析
        let (cacheable, ttl) = ResponseCachePlugin::parse_cache_control(
            Some("public, max-age=120, s-maxage=600"),
            300,
        );
        assert!(cacheable);
        assert_eq!(ttl, Duration::from_secs(600));

        // 缺省回退
        let (cacheable, ttl) = ResponseCachePlugin::parse_cache_control(None, 300);
        assert!(cacheable);
        assert_eq!(ttl, Duration::from_secs(300));
    }

    #[test]
    fn test_conditional_request_matchers() {
        // If-None-Match 测试
        assert!(matches_if_none_match("*", "\"xyzzy\""));
        assert!(matches_if_none_match("\"xyzzy\"", "\"xyzzy\""));
        assert!(matches_if_none_match("W/\"xyzzy\"", "\"xyzzy\""));
        assert!(matches_if_none_match("\"xyzzy\"", "W/\"xyzzy\""));
        assert!(matches_if_none_match(
            "\"foo\", \"bar\", W/\"xyzzy\"",
            "\"xyzzy\""
        ));
        assert!(!matches_if_none_match("\"foo\", \"bar\"", "\"xyzzy\""));

        // If-Modified-Since 测试
        let date_past = "Sun, 06 Nov 1994 08:49:37 GMT";
        let date_future = "Sun, 06 Nov 1994 09:49:37 GMT";
        // 缓存修改时间早于或等于 IMS -> 未修改 (返回 304)
        assert!(is_not_modified_since(date_future, date_past));
        assert!(is_not_modified_since(date_past, date_past));
        // 缓存修改时间晚于 IMS -> 已修改
        assert!(!is_not_modified_since(date_past, date_future));
    }

    #[test]
    fn test_should_bypass_cache() {
        assert!(should_bypass_cache("no-cache"));
        assert!(should_bypass_cache("no-store"));
        assert!(should_bypass_cache("max-age=0"));
        assert!(should_bypass_cache("public, max-age=0, must-revalidate"));
        // 不应误伤 max-age=0123 / max-age=60 / public
        assert!(!should_bypass_cache("max-age=0123"));
        assert!(!should_bypass_cache("public, max-age=60"));
        assert!(!should_bypass_cache("public"));
    }

    #[tokio::test]
    async fn test_vary_header_fail_closed_and_multi_headers() {
        let config = ResponseCacheConfig {
            default_ttl_secs: 60,
            max_entries: 100,
            max_memory_bytes: 1024 * 1024,
            max_body_size: 1024,
            cacheable_status: vec![200],
            cacheable_methods: vec!["GET".to_string()],
            vary_query: true,
            vary_headers: vec!["X-User".to_string()],
        };
        let plugin = ResponseCachePlugin::new(config).unwrap();

        // 1. 未配置的 Vary 维度 (如 Vary: Accept-Language) 触发 Fail-Closed 拒绝缓存
        let mut ctx = GatewayCtx::default();
        ctx.set_state(PendingCacheState {
            cache_key: "k1".to_string(),
            status: 200,
            headers: vec![],
            etag: None,
            last_modified: None,
            ttl: Duration::from_secs(60),
            body_buffer: vec![],
            max_body_size: 1024,
            has_auth_header: false,
            skip: false,
        });

        let mut resp_uncovered = ResponseHeader::build(200, None).unwrap();
        resp_uncovered
            .insert_header("Vary", "Accept-Language")
            .unwrap();

        // 模拟 response_filter: 遍历 Vary
        for v in resp_uncovered.headers.get_all(http::header::VARY) {
            if let Ok(v_str) = v.to_str() {
                for directive in v_str.split(',') {
                    let h = directive.trim().to_ascii_lowercase();
                    if h.is_empty() {
                        continue;
                    }
                    if h == "*" || !plugin.vary_headers.contains(&h) {
                        ctx.get_state_mut::<PendingCacheState>().unwrap().skip = true;
                    }
                }
            }
        }
        assert!(
            ctx.get_state::<PendingCacheState>().unwrap().skip,
            "未配置的 Vary 维度必须拒绝缓存"
        );

        // 2. 已覆盖的 Vary 维度 (Vary: x-user) 与空值 (Vary: ) 允许缓存
        let mut ctx2 = GatewayCtx::default();
        ctx2.set_state(PendingCacheState {
            cache_key: "k2".to_string(),
            status: 200,
            headers: vec![],
            etag: None,
            last_modified: None,
            ttl: Duration::from_secs(60),
            body_buffer: vec![],
            max_body_size: 1024,
            has_auth_header: false,
            skip: false,
        });

        let mut resp_covered = ResponseHeader::build(200, None).unwrap();
        resp_covered.insert_header("Vary", "X-User, ").unwrap();

        for v in resp_covered.headers.get_all(http::header::VARY) {
            if let Ok(v_str) = v.to_str() {
                for directive in v_str.split(',') {
                    let h = directive.trim().to_ascii_lowercase();
                    if h.is_empty() {
                        continue;
                    }
                    if h == "*" || !plugin.vary_headers.contains(&h) {
                        ctx2.get_state_mut::<PendingCacheState>().unwrap().skip = true;
                    }
                }
            }
        }
        assert!(
            !ctx2.get_state::<PendingCacheState>().unwrap().skip,
            "已覆盖的 Vary 维度必须允许缓存"
        );
    }

    #[test]
    fn test_auth_cache_isolation_without_vary() {
        // 未在 vary_headers 中配置凭据维度时，带 Authorization 凭据的请求在写侧必须跳过缓存
        let config = ResponseCacheConfig {
            default_ttl_secs: 60,
            max_entries: 10000,
            max_memory_bytes: 1024 * 1024,
            max_body_size: 1024,
            cacheable_status: vec![200],
            cacheable_methods: vec!["GET".to_string()],
            vary_query: true,
            vary_headers: vec![],
        };
        let plugin = ResponseCachePlugin::new(config).unwrap();

        let mut ctx = GatewayCtx::default();
        ctx.set_state(PendingCacheState {
            cache_key: "auth_key".to_string(),
            status: 200,
            headers: vec![],
            etag: None,
            last_modified: None,
            ttl: Duration::from_secs(60),
            body_buffer: vec![],
            max_body_size: 1024,
            has_auth_header: true,
            skip: false,
        });

        // 模拟 response_filter: 检查凭据与 public 响应
        let state = ctx.get_state_mut::<PendingCacheState>().unwrap();
        if state.has_auth_header {
            let auth_in_vary = plugin.vary_headers.iter().any(|h| {
                h.eq_ignore_ascii_case("authorization") || h.eq_ignore_ascii_case("cookie")
            });
            if !auth_in_vary {
                state.skip = true;
            }
        }

        assert!(
            ctx.get_state::<PendingCacheState>().unwrap().skip,
            "未配置 Authorization Vary 时带凭据响应必须禁止写入公共共享缓存"
        );
    }
}
