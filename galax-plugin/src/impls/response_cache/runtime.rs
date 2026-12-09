use super::ResponseCacheConfig;

/// ResponseCache 可热更新运行时配置。
pub(super) struct ResponseCacheRuntime {
    /// Key 维度命名空间；不包含 default_ttl，TTL 调整不会导致全量缓存穿透。
    pub(super) namespace: String,
    pub(super) default_ttl_secs: u64,
    pub(super) max_body_size: usize,
    pub(super) cacheable_status: Vec<u16>,
    pub(super) cacheable_methods: Vec<String>,
    pub(super) vary_query: bool,
    pub(super) vary_headers: Vec<String>,
}

pub(super) fn build_runtime(config: &ResponseCacheConfig) -> ResponseCacheRuntime {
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
