mod config;

use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::PluginCtx;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use arc_swap::ArcSwap;
use bytes::Bytes;
pub use config::{CacheEntry, ResponseCacheConfig};
use config::{
    PendingCacheState, SHARED_CACHE_DEFAULT_BYTES, SHARED_CACHE_DEFAULT_ENTRIES,
    build_bounded_cache, is_not_modified_since, matches_if_none_match, parse_cache_control,
    shared_response_cache, should_bypass_cache,
};
use mini_moka::sync::Cache;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// ResponseCache 可热更新运行时配置。
struct ResponseCacheRuntime {
    /// Key 维度命名空间；不包含 default_ttl，TTL 调整不会导致全量缓存穿透。
    namespace: String,
    default_ttl_secs: u64,
    max_body_size: usize,
    cacheable_status: Vec<u16>,
    cacheable_methods: Vec<String>,
    vary_query: bool,
    vary_headers: Vec<String>,
}

/// HTTP 响应缓存插件：对可缓存的请求在网关层缓存响应，短路返回以极大降低后端压力与延迟。
pub struct ResponseCachePlugin {
    cache: Cache<String, Arc<CacheEntry>>,
    runtime: ArcSwap<ResponseCacheRuntime>,
    max_memory_bytes: u64,
    max_entries: usize,
}

fn build_runtime(config: &ResponseCacheConfig) -> ResponseCacheRuntime {
    let cacheable_methods: Vec<String> = config
        .cacheable_methods
        .iter()
        .map(|method| method.to_uppercase())
        .collect();
    let vary_headers: Vec<String> = config
        .vary_headers
        .iter()
        .map(|header| header.trim().to_lowercase())
        .filter(|header| !header.is_empty())
        .collect();
    let namespace = format!(
        "{}:{:?}:{:?}:{:?}:{:?}",
        config.max_body_size,
        config.vary_query,
        config.cacheable_status,
        cacheable_methods,
        vary_headers
    );
    ResponseCacheRuntime {
        namespace,
        default_ttl_secs: config.default_ttl_secs,
        max_body_size: config.max_body_size,
        cacheable_status: config.cacheable_status.clone(),
        cacheable_methods,
        vary_query: config.vary_query,
        vary_headers,
    }
}

impl ResponseCachePlugin {
    pub fn new(config: ResponseCacheConfig) -> anyhow::Result<Self> {
        let uses_default_bounds = config.max_memory_bytes == SHARED_CACHE_DEFAULT_BYTES
            && config.max_entries == SHARED_CACHE_DEFAULT_ENTRIES;
        let cache = if !uses_default_bounds && config.max_memory_bytes > 0 {
            build_bounded_cache(config.max_memory_bytes, config.max_entries)
        } else {
            shared_response_cache().clone()
        };

        let runtime = build_runtime(&config);
        Ok(Self {
            cache,
            runtime: ArcSwap::from_pointee(runtime),
            max_memory_bytes: config.max_memory_bytes,
            max_entries: config.max_entries,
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
        let runtime = self.runtime.load();
        let host_part = host.map(|h| h.to_ascii_lowercase()).unwrap_or_default();
        let method_upper = method.to_uppercase();

        let mut header_part = String::new();
        if !runtime.vary_headers.is_empty() {
            if let Some(hdrs) = headers {
                let mut pairs = Vec::new();
                for h_name in &runtime.vary_headers {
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
            Some(q) if runtime.vary_query && !q.is_empty() => q,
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
        parse_cache_control(cc_header, default_ttl)
    }
}
impl GatewayPlugin for ResponseCachePlugin {
    fn name(&self) -> &str {
        "ResponseCache"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
            | PluginPhases::RESPONSE_FILTER
            | PluginPhases::RESPONSE_BODY_FILTER
    }

    fn try_reconfigure(&self, args: Option<&serde_json::Value>) -> crate::PluginResult<bool> {
        let val = match args {
            Some(serde_json::Value::Null) | None => serde_json::json!({}),
            Some(value) => value.clone(),
        };
        let config: ResponseCacheConfig = serde_json::from_value(val)?;
        if config.max_memory_bytes != self.max_memory_bytes
            || config.max_entries != self.max_entries
        {
            return Ok(false);
        }
        self.runtime.store(Arc::new(build_runtime(&config)));
        Ok(true)
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let runtime = self.runtime.load();
            let req_header = session.req_header();
            let method = req_header.method.as_str();

            // 1. 检查方法是否可缓存
            if !runtime.cacheable_methods.iter().any(|m| m == method) {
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
            let raw_key =
                self.build_cache_key(host, method, path, query, Some(&req_header.headers));
            let cache_key = format!("[{}]{}", runtime.namespace, raw_key);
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
                        let auth_in_vary = runtime.vary_headers.iter().any(|h| {
                            h.eq_ignore_ascii_case("authorization")
                                || h.eq_ignore_ascii_case("cookie")
                        });
                        if !auth_in_vary {
                            false
                        } else {
                            let cc_header = entry
                                .headers
                                .iter()
                                .find(|(k, _)| k == http::header::CACHE_CONTROL)
                                .and_then(|(_, v)| v.to_str().ok())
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
                            if let Some(ims) =
                                req_header.headers.get(http::header::IF_MODIFIED_SINCE)
                            {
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
                        let mut headers_vec = Vec::with_capacity(entry.headers.len() + 2);
                        for (k, v) in entry.headers.iter() {
                            if let Ok(v_str) = v.to_str() {
                                headers_vec.push((k.as_str().to_string(), v_str.to_string()));
                            }
                        }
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
                headers: Arc::from([]),
                etag: None,
                last_modified: None,
                ttl: Duration::from_secs(runtime.default_ttl_secs),
                collector: BodyBufferCollector::new(runtime.max_body_size),
                has_auth_header,
                skip: false,
            };
            ctx.set_state(state);

            Ok(PluginAction::Continue)
        })())
    }

    fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<()> {
        let runtime = self.runtime.load();
        // 注入 X-Cache: MISS 响应头
        let _ = upstream_response.insert_header("X-Cache", "MISS");

        let status = upstream_response.status.as_u16();

        // 检查状态码是否允许缓存
        if !runtime.cacheable_status.contains(&status) {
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
                    if h == "*" || !runtime.vary_headers.contains(&h) {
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
                let auth_in_vary = runtime.vary_headers.iter().any(|h| {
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

        let (cacheable, ttl) =
            Self::parse_cache_control(cc_val.as_deref(), runtime.default_ttl_secs);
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
        let mut headers = Vec::with_capacity(upstream_response.headers.len());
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
            headers.push((name.clone(), val.clone()));
        }

        if let Some(state) = ctx.get_state_mut::<PendingCacheState>() {
            state.status = status;
            state.headers = Arc::from(headers);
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
        ctx: &mut PluginCtx,
    ) -> crate::PluginResult<PluginAction> {
        let Some(state) = ctx.get_state_mut::<PendingCacheState>() else {
            return Ok(PluginAction::Continue);
        };

        if state.skip {
            return Ok(PluginAction::Continue);
        }

        match state.collector.tap_chunk(body.as_ref(), end_of_stream) {
            BufferResult::Buffering => {}
            BufferResult::Exceeded { .. } | BufferResult::BudgetExhausted => {
                log::debug!("ResponseCache: 响应体超出 max_body_size, 放弃本次缓存写入");
                state.skip = true;
            }
            BufferResult::Completed(collected_body) => {
                let entry = CacheEntry {
                    status: state.status,
                    headers: state.headers.clone(),
                    body: collected_body,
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
        }

        Ok(PluginAction::Continue)
    }
}

impl GatewayPluginWithConfig for ResponseCachePlugin {
    type Config = ResponseCacheConfig;

    fn validate_config(_config: Self::Config) -> crate::PluginResult<()> {
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    ResponseCachePlugin,
    "ResponseCache",
    "响应缓存 (ResponseCache)",
    "在网关层对可缓存的 HTTP 响应进行 LRU 缓存，支持 Cache-Control、ETag 协商与 Query 排序区分。",
    "traffic"
);

#[cfg(test)]
mod tests;
