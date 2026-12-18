//! ResponseCache 插件配置类型、展示元数据与纯配置校验模块。

use http::header::HeaderName;
use serde::Deserialize;

use crate::{PluginMeta, parse_header_name, parse_plugin_config};

/// ResponseCache 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "ResponseCache",
    title: "响应缓存 (ResponseCache)",
    description: "在网关层对可缓存的 HTTP 响应进行 LRU 缓存，支持 Cache-Control、ETag 协商与 Query 排序区分。",
    category: "traffic",
};

/// 默认缓存 TTL（秒）。
pub fn default_300() -> u64 {
    300
}

/// 默认最大缓存条目数。
pub fn default_10000() -> usize {
    10000
}

/// 默认单条缓存最大响应体大小（1MB）。
pub fn default_1mb() -> usize {
    1024 * 1024 // 默认 1MB
}

/// 默认响应缓存占用最大内存上限（512MB）。
pub fn default_512mb() -> u64 {
    512 * 1024 * 1024 // 默认 512MB
}

/// 默认可缓存状态码列表。
pub fn default_cacheable_status() -> Vec<u16> {
    vec![200]
}

/// 默认可缓存 HTTP 方法列表。
pub fn default_cacheable_methods() -> Vec<String> {
    vec!["GET".to_string()]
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
    #[serde(default = "crate::default_true")]
    pub vary_query: bool,
    /// 参与生成缓存 Key 的请求头列表（不区分大小写，例如 ["X-User", "Accept-Language"]），默认空列表
    #[serde(default)]
    pub vary_headers: Vec<String>,
}

impl Default for ResponseCacheConfig {
    fn default() -> Self {
        Self {
            default_ttl_secs: default_300(),
            max_entries: default_10000(),
            max_memory_bytes: default_512mb(),
            max_body_size: default_1mb(),
            cacheable_status: default_cacheable_status(),
            cacheable_methods: default_cacheable_methods(),
            vary_query: crate::default_true(),
            vary_headers: Vec::new(),
        }
    }
}

/// 解析配置中的 `vary_headers` 列表为预校验的 HTTP 头名。
///
/// 空白项会被跳过；该函数同时作为纯配置校验与运行时构建的共用辅助，
/// 确保配置预检与实例化对非法头名采用同一判据与中文错误文案。
///
/// # Errors
/// `vary_headers` 包含非法 HTTP 头名时返回中文错误。
pub fn parse_vary_headers(raw_headers: &[String]) -> anyhow::Result<Vec<HeaderName>> {
    let mut vary_headers = Vec::with_capacity(raw_headers.len());
    for raw in raw_headers {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        vary_headers.push(parse_header_name(trimmed, "ResponseCache vary_headers")?);
    }
    Ok(vary_headers)
}

/// 校验响应缓存插件配置语义合法性。
///
/// # Errors
/// `vary_headers` 包含非法 HTTP 头名时返回中文错误。
pub fn validate_response_cache_config(config: &ResponseCacheConfig) -> anyhow::Result<()> {
    if config.default_ttl_secs == 0 {
        anyhow::bail!("ResponseCache default_ttl_secs 必须大于 0");
    }
    if config.max_entries == 0 {
        anyhow::bail!("ResponseCache max_entries 必须大于 0");
    }
    if config.max_memory_bytes == 0 {
        anyhow::bail!("ResponseCache max_memory_bytes 必须大于 0");
    }
    if config.max_body_size == 0 {
        anyhow::bail!("ResponseCache max_body_size 必须大于 0");
    }
    if config.cacheable_status.is_empty()
        || config
            .cacheable_status
            .iter()
            .any(|status| !(100..=599).contains(status))
    {
        anyhow::bail!("ResponseCache cacheable_status 必须为非空且落在 100..=599 的状态码列表");
    }
    if config.cacheable_methods.is_empty() {
        anyhow::bail!("ResponseCache cacheable_methods 不能为空");
    }
    for method in &config.cacheable_methods {
        let trimmed = method.trim();
        if trimmed.is_empty()
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_lowercase())
        {
            anyhow::bail!("ResponseCache cacheable_methods 包含非法方法名 [{method}]");
        }
    }
    parse_vary_headers(&config.vary_headers)?;
    Ok(())
}

/// 从 JSON 参数解析并校验 ResponseCache 插件配置。
///
/// # Errors
/// JSON 结构不符合配置 Schema 或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: ResponseCacheConfig = parse_plugin_config(args)?;
    validate_response_cache_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
