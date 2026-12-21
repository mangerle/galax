//! ExtAuthz 外部 HTTP 鉴权插件配置、展示元数据与纯配置校验。

use http::header::HeaderName;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{PluginMeta, parse_header_name, parse_plugin_config};

/// ExtAuthz 插件展示元数据（归类为 `auth` 敏感安全插件）。
pub const META: PluginMeta = PluginMeta {
    name: "ExtAuthz",
    title: "外部 HTTP 鉴权 (ExtAuthz)",
    description: "通过 HTTP 回调外部鉴权服务，支持超时降级、头白名单注入与短时 TTL 结果缓存",
    category: "auth",
};

/// ExtAuthz 插件顶层配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExtAuthzConfig {
    /// 外部鉴权服务地址（必须为合法的 `http://` 或 `https://` URL）。
    pub endpoint: String,
    /// 单次外部鉴权调用超时时间（毫秒，默认 200ms，范围 1..=30000）。
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// 外部服务不可达、超时或 5xx 时是否放行（默认 `false`，Fail-Closed）。
    #[serde(default)]
    pub failure_mode_allow: bool,
    /// 当 `failure_mode_allow` 为 `false` 且调用异常时返回的 HTTP 状态码（默认 403，范围 400..=599）。
    #[serde(default = "default_status_on_error")]
    pub status_on_error: u16,
    /// 向外部鉴权服务透传的请求头白名单；为空时透传全部非逐跳请求头。
    #[serde(default)]
    pub include_request_headers: Vec<String>,
    /// 鉴权放行时允许从外部响应注入到上游请求的头白名单（防头覆盖攻击，默认空）。
    #[serde(default)]
    pub allowed_upstream_headers: Vec<String>,
    /// 鉴权拒绝时允许透传给客户端的响应头白名单（如 `WWW-Authenticate`）。
    #[serde(default)]
    pub allowed_client_headers_on_deny: Vec<String>,
    /// 鉴权结果缓存 TTL（秒，0 表示关闭缓存，最大 86400）。
    #[serde(default)]
    pub cache_ttl_secs: u64,
    /// 开启缓存时参与生成缓存键的请求头列表（默认 `["authorization"]`）。
    #[serde(default = "default_cache_key_headers")]
    pub cache_key_headers: Vec<String>,
    /// 开启缓存时是否将 HTTP 方法与请求路径纳入缓存键（默认 `true`）。
    #[serde(default = "crate::default_true")]
    pub cache_include_method_path: bool,
    /// 短时结果缓存最大条目数（默认 10000，范围 1..=1_000_000）。
    #[serde(default = "default_cache_max_entries")]
    pub cache_max_entries: u64,
    /// 拒绝响应体读取上限字节数（默认 16 KiB，上限 1 MiB）。
    #[serde(default = "default_max_response_body_bytes")]
    pub max_response_body_bytes: usize,
}

fn default_timeout_ms() -> u64 {
    200
}

fn default_status_on_error() -> u16 {
    403
}

fn default_cache_key_headers() -> Vec<String> {
    vec!["authorization".to_string()]
}

fn default_cache_max_entries() -> u64 {
    10_000
}

fn default_max_response_body_bytes() -> usize {
    16 * 1024
}

/// 经校验与预解析的 ExtAuthz 配置产物，供运行时直接消费避免重复解析。
#[derive(Debug, Clone)]
pub struct CompiledExtAuthzSpec {
    pub endpoint: String,
    pub timeout_ms: u64,
    pub failure_mode_allow: bool,
    pub status_on_error: u16,
    pub include_request_headers: Vec<HeaderName>,
    pub allowed_upstream_headers: Vec<HeaderName>,
    pub allowed_client_headers_on_deny: Vec<HeaderName>,
    pub cache_ttl_secs: u64,
    pub cache_key_headers: Vec<HeaderName>,
    pub cache_include_method_path: bool,
    pub cache_max_entries: u64,
    pub max_response_body_bytes: usize,
}

/// 校验并编译 ExtAuthz 配置（单源校验，管理端与数据面共用）。
///
/// # Errors
/// endpoint 非法、超时/状态码/缓存容量越界或任一头名不合法时返回中文错误。
pub fn compile_ext_authz_config(config: &ExtAuthzConfig) -> anyhow::Result<CompiledExtAuthzSpec> {
    let endpoint = config.endpoint.trim();
    if endpoint.is_empty() {
        anyhow::bail!("ExtAuthz endpoint 不能为空");
    }
    let parsed_url = Url::parse(endpoint)
        .map_err(|err| anyhow::anyhow!("ExtAuthz endpoint URL 非法 [{endpoint}]: {err}"))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        anyhow::bail!(
            "ExtAuthz endpoint 仅支持 http:// 或 https:// 协议，实际为 [{}]",
            parsed_url.scheme()
        );
    }
    if parsed_url.host_str().is_none() {
        anyhow::bail!("ExtAuthz endpoint 缺少主机名 [{endpoint}]");
    }

    if config.timeout_ms == 0 || config.timeout_ms > 30_000 {
        anyhow::bail!(
            "ExtAuthz timeout_ms 必须在 1..=30000 毫秒之间，实际为 {}",
            config.timeout_ms
        );
    }
    if !(400..=599).contains(&config.status_on_error) {
        anyhow::bail!(
            "ExtAuthz status_on_error 必须在 400..=599 之间，实际为 {}",
            config.status_on_error
        );
    }
    if config.cache_ttl_secs > 86_400 {
        anyhow::bail!(
            "ExtAuthz cache_ttl_secs 不能超过 86400 秒，实际为 {}",
            config.cache_ttl_secs
        );
    }
    if config.cache_max_entries == 0 || config.cache_max_entries > 1_000_000 {
        anyhow::bail!(
            "ExtAuthz cache_max_entries 必须在 1..=1000000 之间，实际为 {}",
            config.cache_max_entries
        );
    }
    if config.max_response_body_bytes == 0 || config.max_response_body_bytes > 1024 * 1024 {
        anyhow::bail!(
            "ExtAuthz max_response_body_bytes 必须在 1..=1048576 字节之间，实际为 {}",
            config.max_response_body_bytes
        );
    }

    let include_request_headers = parse_header_list(
        &config.include_request_headers,
        "ExtAuthz include_request_headers",
    )?;
    let allowed_upstream_headers = parse_header_list(
        &config.allowed_upstream_headers,
        "ExtAuthz allowed_upstream_headers",
    )?;
    let allowed_client_headers_on_deny = parse_header_list(
        &config.allowed_client_headers_on_deny,
        "ExtAuthz allowed_client_headers_on_deny",
    )?;
    let cache_key_headers =
        parse_header_list(&config.cache_key_headers, "ExtAuthz cache_key_headers")?;

    if config.cache_ttl_secs > 0
        && cache_key_headers.is_empty()
        && !config.cache_include_method_path
    {
        anyhow::bail!(
            "ExtAuthz 启用缓存时，cache_key_headers 与 cache_include_method_path 不能同时为空/关闭"
        );
    }

    Ok(CompiledExtAuthzSpec {
        endpoint: endpoint.to_string(),
        timeout_ms: config.timeout_ms,
        failure_mode_allow: config.failure_mode_allow,
        status_on_error: config.status_on_error,
        include_request_headers,
        allowed_upstream_headers,
        allowed_client_headers_on_deny,
        cache_ttl_secs: config.cache_ttl_secs,
        cache_key_headers,
        cache_include_method_path: config.cache_include_method_path,
        cache_max_entries: config.cache_max_entries,
        max_response_body_bytes: config.max_response_body_bytes,
    })
}

fn parse_header_list(items: &[String], label: &str) -> anyhow::Result<Vec<HeaderName>> {
    let mut parsed = Vec::with_capacity(items.len());
    for raw in items {
        let name = parse_header_name(raw.trim(), label)?;
        if !parsed.contains(&name) {
            parsed.push(name);
        }
    }
    Ok(parsed)
}

/// 校验 ExtAuthz 插件配置合法性。
///
/// # Errors
/// 配置字段非法时返回中文错误。
pub fn validate_ext_authz_config(config: &ExtAuthzConfig) -> anyhow::Result<()> {
    compile_ext_authz_config(config).map(|_| ())
}

/// 从 JSON 参数解析并校验 ExtAuthz 插件配置。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: ExtAuthzConfig = parse_plugin_config(args)?;
    validate_ext_authz_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valid_http_configs_pass_validation() {
        assert!(
            validate_config_args(Some(&json!({
                "endpoint": "http://127.0.0.1:9100/auth",
                "timeout_ms": 300,
                "allowed_upstream_headers": ["X-User-Id", "X-Tenant-Id"],
                "cache_ttl_secs": 30
            })))
            .is_ok()
        );
        assert!(
            validate_config_args(Some(&json!({
                "endpoint": "https://authz.internal/verify",
                "failure_mode_allow": true
            })))
            .is_ok()
        );
    }

    #[test]
    fn invalid_configs_are_rejected() {
        for bad in [
            json!({"endpoint": ""}),
            json!({"endpoint": "ftp://auth.local/check"}),
            json!({"endpoint": "http://127.0.0.1:8080", "timeout_ms": 0}),
            json!({"endpoint": "http://127.0.0.1:8080", "status_on_error": 200}),
            json!({"endpoint": "http://127.0.0.1:8080", "allowed_upstream_headers": ["Bad Header"]}),
            json!({
                "endpoint": "http://127.0.0.1:8080",
                "cache_ttl_secs": 60,
                "cache_key_headers": [],
                "cache_include_method_path": false
            }),
        ] {
            assert!(
                validate_config_args(Some(&bad)).is_err(),
                "非法 ExtAuthz 配置应被拒绝: {bad}"
            );
        }
    }
}
