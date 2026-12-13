use super::ResponseCacheConfig;
use http::header::HeaderName;
use std::str::FromStr;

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
    let mut vary_headers = Vec::with_capacity(config.vary_headers.len());
    for raw in &config.vary_headers {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let header_name = HeaderName::from_str(trimmed).map_err(|e| {
            anyhow::anyhow!(
                "ResponseCache vary_headers 包含非法 HTTP 头名 [{}]: {}",
                raw,
                e
            )
        })?;
        vary_headers.push(header_name);
    }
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
