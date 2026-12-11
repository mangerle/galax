mod config;
mod key;
mod runtime;

use crate::runtime::BodyBudgetCell;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig};
use arc_swap::ArcSwap;
pub use config::{CacheEntry, ResponseCacheConfig, ResponseCachePool};
use config::{
    PendingCacheState, SHARED_CACHE_DEFAULT_BYTES, SHARED_CACHE_DEFAULT_ENTRIES,
    build_bounded_cache, is_not_modified_since, matches_if_none_match, parse_cache_control,
    should_bypass_cache,
};
pub use key::ResponseCacheKey;
use key::{CacheKeyScope, ResponseCacheKeyInput};
use mini_moka::sync::Cache;
use runtime::{ResponseCacheRuntime, build_runtime};
use std::sync::Arc;
use std::time::Duration;

/// HTTP 响应缓存插件：对可缓存的请求在网关层缓存响应，短路返回以极大降低后端压力与延迟。
pub struct ResponseCachePlugin {
    cache: ArcSwap<Cache<ResponseCacheKey, Arc<CacheEntry>>>,
    runtime: ResponseCacheRuntime,
    max_memory_bytes: u64,
    max_entries: usize,
    body_budget: BodyBudgetCell,
}

impl ResponseCachePlugin {
    pub fn new(config: ResponseCacheConfig) -> anyhow::Result<Self> {
        let uses_default_bounds = config.max_memory_bytes == SHARED_CACHE_DEFAULT_BYTES
            && config.max_entries == SHARED_CACHE_DEFAULT_ENTRIES;
        let cache = if !uses_default_bounds && config.max_memory_bytes > 0 {
            build_bounded_cache(config.max_memory_bytes, config.max_entries)
        } else {
            ResponseCachePool::default().cache()
        };

        let runtime = build_runtime(&config);
        Ok(Self {
            cache: ArcSwap::from_pointee(cache),
            runtime,
            max_memory_bytes: config.max_memory_bytes,
            max_entries: config.max_entries,
            body_budget: BodyBudgetCell::default(),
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
    ) -> ResponseCacheKey {
        let runtime = &self.runtime;
        ResponseCacheKey::build(ResponseCacheKeyInput {
            runtime,
            host,
            method,
            path,
            query,
            headers,
            scope: CacheKeyScope::Shared,
        })
    }

    fn build_scoped_cache_key(
        &self,
        scope: &str,
        host: Option<&str>,
        method: &str,
        path: &str,
        query: Option<&str>,
        headers: Option<&http::HeaderMap>,
    ) -> ResponseCacheKey {
        let runtime = &self.runtime;
        ResponseCacheKey::build(ResponseCacheKeyInput {
            runtime,
            host,
            method,
            path,
            query,
            headers,
            scope: CacheKeyScope::Route(scope),
        })
    }

    /// 解析上游 Cache-Control 确定 TTL 与是否允许缓存 (RFC 7234)
    fn parse_cache_control(cc_header: Option<&str>, default_ttl: u64) -> (bool, Duration) {
        parse_cache_control(cc_header, default_ttl)
    }
}
mod filters;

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
