use super::ResponseCacheConfig;
use galax_plugin_schema::response_cache::parse_vary_headers;
use http::header::HeaderName;

/// ResponseCache 可热更新运行时配置。
pub(super) struct ResponseCacheRuntime {
    /// Key 维度命名空间；不包含 default_ttl，TTL 调整不会导致全量缓存穿透。
    pub(super) namespace: String,
    pub(super) default_ttl_secs: u64,
    pub(super) max_body_size: usize,
    pub(super) cacheable_status: Vec<u16>,
    pub(super) cacheable_methods: Vec<String>,
    pub(super) vary_query: bool,
    pub(super) vary_headers: Vec<HeaderName>,
}

pub(super) fn build_runtime(config: &ResponseCacheConfig) -> anyhow::Result<ResponseCacheRuntime> {
    let cacheable_methods: Vec<String> = config
        .cacheable_methods
        .iter()
        .map(|method| method.to_uppercase())
        .collect();
    let vary_headers = parse_vary_headers(&config.vary_headers)?;
    let namespace = format!(
        "{}:{:?}:{:?}:{:?}:{:?}",
        config.max_body_size,
        config.vary_query,
        config.cacheable_status,
        cacheable_methods,
        vary_headers
    );
    Ok(ResponseCacheRuntime {
        namespace,
        default_ttl_secs: config.default_ttl_secs,
        max_body_size: config.max_body_size,
        cacheable_status: config.cacheable_status.clone(),
        cacheable_methods,
        vary_query: config.vary_query,
        vary_headers,
    })
}
