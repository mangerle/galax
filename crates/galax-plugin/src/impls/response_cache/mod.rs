mod auth_policy;
mod config;
mod headers;
mod key;
mod runtime;

use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig};
use config::PendingCacheResponse;
pub(crate) use config::PendingCacheState;
pub use config::{CacheEntry, ResponseCachePool};
use config::{
    SHARED_CACHE_DEFAULT_BYTES, SHARED_CACHE_DEFAULT_ENTRIES, build_bounded_cache,
    is_not_modified_since, matches_if_none_match, parse_cache_control, should_bypass_cache,
};
pub use galax_plugin_schema::response_cache::*;
pub use key::ResponseCacheKey;
use key::{CacheKeyScope, ResponseCacheKeyInput};
use mini_moka::sync::Cache;
use runtime::{ResponseCacheRuntime, build_runtime};
use std::sync::Arc;
use std::time::Duration;

/// HTTP 响应缓存插件：对可缓存的请求在网关层缓存响应，短路返回以极大降低后端压力与延迟。
pub struct ResponseCachePlugin {
    cache: Arc<Cache<ResponseCacheKey, Arc<CacheEntry>>>,
    runtime: ResponseCacheRuntime,
    max_memory_bytes: u64,
    max_entries: usize,
    body_budget: BodyMemoryBudget,
}

impl ResponseCachePlugin {
    /// 使用配置与网关构建上下文一次性初始化缓存后端与 Body 预算（消除构造后 `OnceLock` 二次注入）。
    ///
    /// 默认容量配置直接绑定网关共享池 `ResponseCachePool`（上下文未提供时构造私有默认池）；
    /// 用户显式指定非默认 `max_memory_bytes`/`max_entries` 时保留插件独享缓存。
    pub fn with_context(
        config: ResponseCacheConfig,
        context: &PluginBuildContext,
    ) -> anyhow::Result<Self> {
        let runtime = build_runtime(&config)?;
        let uses_default_bounds = config.max_memory_bytes == SHARED_CACHE_DEFAULT_BYTES
            && config.max_entries == SHARED_CACHE_DEFAULT_ENTRIES;
        let cache = if !uses_default_bounds && config.max_memory_bytes > 0 {
            Arc::new(build_bounded_cache(
                config.max_memory_bytes,
                config.max_entries,
            ))
        } else if let Some(pool) = context.response_cache() {
            Arc::new(pool.cache())
        } else {
            Arc::new(ResponseCachePool::default().cache())
        };

        Ok(Self {
            cache,
            runtime,
            max_memory_bytes: config.max_memory_bytes,
            max_entries: config.max_entries,
            body_budget: context.body_budget(),
        })
    }

    pub fn new(config: ResponseCacheConfig) -> anyhow::Result<Self> {
        Self::with_context(config, &PluginBuildContext::default())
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

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Self::create_with_config_and_context(config, &PluginBuildContext::default())
    }

    fn create_with_config_and_context(
        config: Self::Config,
        context: &PluginBuildContext,
    ) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::with_context(config, context).map_err(
            |error| crate::PluginError::construction(META.name, error),
        )?))
    }
}

crate::register_plugin!(
    ResponseCachePlugin,
    galax_plugin_schema::response_cache::META
);

#[cfg(test)]
mod tests;
