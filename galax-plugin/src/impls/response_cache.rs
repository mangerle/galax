use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use bytes::Bytes;
use mini_moka::sync::Cache;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashMap;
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
    /// 最大缓存条目数，LRU 淘汰
    #[serde(default = "default_10000")]
    pub max_entries: usize,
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
    skip: bool,
}

/// HTTP 响应缓存插件：对可缓存的请求在网关层缓存响应，短路返回以极大降低后端压力与延迟。
pub struct ResponseCachePlugin {
    cache: Cache<String, Arc<CacheEntry>>,
    default_ttl_secs: u64,
    max_body_size: usize,
    cacheable_status: Vec<u16>,
    cacheable_methods: Vec<String>,
    vary_query: bool,
}

impl ResponseCachePlugin {
    pub fn new(config: ResponseCacheConfig) -> anyhow::Result<Self> {
        let max_entries = if config.max_entries == 0 {
            10000
        } else {
            config.max_entries
        };

        let cache = Cache::builder().max_capacity(max_entries as u64).build();

        let cacheable_methods = config
            .cacheable_methods
            .into_iter()
            .map(|m| m.to_uppercase())
            .collect();

        Ok(Self {
            cache,
            default_ttl_secs: config.default_ttl_secs,
            max_body_size: config.max_body_size,
            cacheable_status: config.cacheable_status,
            cacheable_methods,
            vary_query: config.vary_query,
        })
    }

    /// 规范化生成缓存 Key："{METHOD}:{PATH}[:{SORTED_QUERY}]"
    pub fn build_cache_key(&self, method: &str, path: &str, query: Option<&str>) -> String {
        let method_upper = method.to_uppercase();
        if !self.vary_query || query.is_none() || query.unwrap().is_empty() {
            return format!("{}:{}", method_upper, path);
        }

        let q = query.unwrap();
        let mut pairs: Vec<&str> = q.split('&').filter(|p| !p.is_empty()).collect();
        pairs.sort_unstable();
        let sorted_query = pairs.join("&");
        format!("{}:{}?{}", method_upper, path, sorted_query)
    }

    /// 解析上游 Cache-Control 确定 TTL 与是否允许缓存
    fn parse_cache_control(cc_header: Option<&str>, default_ttl: u64) -> (bool, Duration) {
        let Some(cc) = cc_header else {
            return (true, Duration::from_secs(default_ttl));
        };

        let lower = cc.to_lowercase();
        // no-store 或 private 禁止网关共享缓存
        if lower.contains("no-store") || lower.contains("private") {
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

#[async_trait]
impl GatewayPlugin for ResponseCachePlugin {
    fn name(&self) -> &str {
        "ResponseCache"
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

        // 2. 检查请求端缓存绕过指令 (Cache-Control: no-cache / no-store / Pragma: no-cache)
        if let Some(cc) = req_header.headers.get(http::header::CACHE_CONTROL) {
            if let Ok(cc_str) = cc.to_str() {
                let lower = cc_str.to_lowercase();
                if lower.contains("no-cache") || lower.contains("no-store") {
                    return Ok(PluginAction::Continue);
                }
            }
        }
        if let Some(pragma) = req_header.headers.get(http::header::PRAGMA) {
            if let Ok(p_str) = pragma.to_str() {
                if p_str.to_lowercase().contains("no-cache") {
                    return Ok(PluginAction::Continue);
                }
            }
        }

        // 3. 计算缓存 Key 并查询
        let path = req_header.uri.path();
        let query = req_header.uri.query();
        let cache_key = self.build_cache_key(method, path, query);

        if let Some(entry) = self.cache.get(&cache_key) {
            let age_secs = entry.created_at.elapsed().as_secs();
            // 检查是否在 TTL 内
            if entry.created_at.elapsed() <= entry.ttl {
                log::debug!(
                    "ResponseCache: 命中缓存 Key [{}] (Age: {}s)",
                    cache_key,
                    age_secs
                );

                // 3.1 条件请求比对 (If-None-Match / If-Modified-Since)
                if let Some(ref etag) = entry.etag {
                    if let Some(inm) = req_header.headers.get(http::header::IF_NONE_MATCH) {
                        if let Ok(inm_str) = inm.to_str() {
                            if inm_str.trim() == etag.trim() {
                                let mut headers_map = HashMap::new();
                                headers_map.insert("ETag".to_string(), etag.clone());
                                headers_map.insert("Age".to_string(), age_secs.to_string());
                                headers_map.insert("X-Cache".to_string(), "HIT".to_string());
                                return Ok(PluginAction::ShortCircuit {
                                    status: 304,
                                    body: Arc::from(""),
                                    headers: Some(headers_map),
                                });
                            }
                        }
                    }
                }

                if let Some(ref last_mod) = entry.last_modified {
                    if let Some(ims) = req_header.headers.get(http::header::IF_MODIFIED_SINCE) {
                        if let Ok(ims_str) = ims.to_str() {
                            if ims_str.trim() == last_mod.trim() {
                                let mut headers_map = HashMap::new();
                                headers_map.insert("Last-Modified".to_string(), last_mod.clone());
                                headers_map.insert("Age".to_string(), age_secs.to_string());
                                headers_map.insert("X-Cache".to_string(), "HIT".to_string());
                                return Ok(PluginAction::ShortCircuit {
                                    status: 304,
                                    body: Arc::from(""),
                                    headers: Some(headers_map),
                                });
                            }
                        }
                    }
                }

                // 3.2 正常缓存命中返回
                let mut headers_map = HashMap::new();
                for (k, v) in &entry.headers {
                    headers_map.insert(k.clone(), v.clone());
                }
                headers_map.insert("Age".to_string(), age_secs.to_string());
                headers_map.insert("X-Cache".to_string(), "HIT".to_string());

                let body_str = match std::str::from_utf8(&entry.body) {
                    Ok(s) => Arc::from(s),
                    Err(_) => {
                        // 若为二进制 body，使用 latin1/safe 转换或直接构造
                        let s: String = entry.body.iter().map(|&b| b as char).collect();
                        Arc::from(s.as_str())
                    }
                };

                return Ok(PluginAction::ShortCircuit {
                    status: entry.status,
                    body: body_str,
                    headers: Some(headers_map),
                });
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
            skip: false,
        };
        ctx.protocol_state = Some(Box::new(state));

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
            if let Some(state_any) = &mut ctx.protocol_state {
                if let Some(state) = state_any.downcast_mut::<PendingCacheState>() {
                    state.skip = true;
                }
            }
            return Ok(());
        }

        // 解析 Cache-Control
        let cc_val = upstream_response
            .headers
            .get(http::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok());

        let (cacheable, ttl) = Self::parse_cache_control(cc_val, self.default_ttl_secs);
        if !cacheable || ttl.is_zero() {
            if let Some(state_any) = &mut ctx.protocol_state {
                if let Some(state) = state_any.downcast_mut::<PendingCacheState>() {
                    state.skip = true;
                }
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

        // 收集可缓存的响应头（过滤逐跳头）
        let mut headers = Vec::new();
        for (name, val) in upstream_response.headers.iter() {
            let name_str = name.as_str();
            if name_str.eq_ignore_ascii_case("connection")
                || name_str.eq_ignore_ascii_case("transfer-encoding")
                || name_str.eq_ignore_ascii_case("upgrade")
            {
                continue;
            }
            if let Ok(v_str) = val.to_str() {
                headers.push((name_str.to_string(), v_str.to_string()));
            }
        }

        if let Some(state_any) = &mut ctx.protocol_state {
            if let Some(state) = state_any.downcast_mut::<PendingCacheState>() {
                state.status = status;
                state.headers = headers;
                state.etag = etag;
                state.last_modified = last_modified;
                state.ttl = ttl;
            }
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
        let Some(state_any) = &mut ctx.protocol_state else {
            return Ok(PluginAction::Continue);
        };

        let Some(state) = state_any.downcast_mut::<PendingCacheState>() else {
            return Ok(PluginAction::Continue);
        };

        if state.skip {
            return Ok(PluginAction::Continue);
        }

        if let Some(chunk) = body {
            if state.body_buffer.len() + chunk.len() > state.max_body_size {
                log::debug!("ResponseCache: 响应体超出 max_body_size, 放弃本次缓存写入");
                state.skip = true;
                state.body_buffer.clear();
                return Ok(PluginAction::Continue);
            }
            state.body_buffer.extend_from_slice(chunk);
        }

        if end_of_stream && !state.skip {
            let entry = CacheEntry {
                status: state.status,
                headers: state.headers.clone(),
                body: Bytes::from(state.body_buffer.clone()),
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

inventory::submit! {
    &AutoPluginCreator::<ResponseCachePlugin>::new("ResponseCache") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_response_cache_config_deserialization() {
        let json = serde_json::json!({
            "default_ttl_secs": 60,
            "max_entries": 5000,
            "max_body_size": 524288,
            "cacheable_status": [200, 301],
            "cacheable_methods": ["GET", "HEAD"],
            "vary_query": true
        });
        let config: ResponseCacheConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.default_ttl_secs, 60);
        assert_eq!(config.max_entries, 5000);
        assert_eq!(config.max_body_size, 524288);
        assert_eq!(config.cacheable_status, vec![200, 301]);
        assert_eq!(config.cacheable_methods, vec!["GET", "HEAD"]);
        assert!(config.vary_query);

        let plugin = ResponseCachePlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_cache_key_generation_and_sorting() {
        let config = ResponseCacheConfig {
            default_ttl_secs: 60,
            max_entries: 100,
            max_body_size: 1024,
            cacheable_status: vec![200],
            cacheable_methods: vec!["GET".to_string()],
            vary_query: true,
        };
        let plugin = ResponseCachePlugin::new(config).unwrap();

        let key1 = plugin.build_cache_key("get", "/api/items", Some("page=1&limit=10"));
        let key2 = plugin.build_cache_key("GET", "/api/items", Some("limit=10&page=1"));
        assert_eq!(key1, key2);
        assert_eq!(key1, "GET:/api/items?limit=10&page=1");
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
}
