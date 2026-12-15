//! API Key 鉴权插件配置类型、展示元数据与纯配置校验。

use std::str::FromStr;

use anyhow::anyhow;
use http::header::HeaderName;
use serde::Deserialize;
use serde_json::Value;

/// API Key 校验规则条目：允许的凭证及其对应客户端标识。
#[derive(Deserialize, Clone, Debug)]
pub struct ApiKeyItem {
    pub key: String,
    pub client_id: String,
}

/// API Key 鉴权插件配置。
#[derive(Deserialize, Debug)]
pub struct ApiKeyConfig {
    /// 允许的 API Key 规则列表
    pub keys: Vec<ApiKeyItem>,
    /// 从请求头提取 API Key 的 Header 键列表（默认 `["X-API-Key", "api-key"]`）
    #[serde(default)]
    pub header_names: Option<Vec<String>>,
    /// 从 URL Query 参数提取 API Key 的参数名列表（默认 `["api_key", "apikey"]`）
    #[serde(default)]
    pub query_names: Option<Vec<String>>,
    /// 验证通过后向下游注入 Consumer/Client 标识的 Header 键名（如 `"X-Consumer-Id"`，可选）
    #[serde(default)]
    pub inject_client_header: Option<String>,
    /// 转发给上游前是否从 Header 中剥离 API Key（默认 `true`）
    #[serde(default = "crate::default_true")]
    pub hide_credentials: bool,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "ApiKey",
    title: "API Key 鉴权 (ApiKey)",
    description: "校验请求头或 Query 参数中的 API Key 凭证，通过 $O(1)$ 常数时间哈希比对，支持 Client ID 注入与凭证自动剥离。",
    category: "auth",
};

/// 校验并解析 HTTP 请求/响应头名（统一配置期解析与中文错误信息）。
///
/// # Errors
/// Header 名称非法时返回包含原始值与解析原因的中文错误。
pub fn parse_header_name(raw: &str, label: &str) -> anyhow::Result<HeaderName> {
    HeaderName::from_str(raw).map_err(|error| anyhow!("无效的{label} [{}]: {}", raw, error))
}

/// 校验 API Key 配置的纯字段约束：规则非空、key 去空白后非空、Header 名称合法。
///
/// # Errors
/// 规则列表为空、任一 key 为空白或 Header 名称非法时返回中文错误。
pub fn validate_config(config: &ApiKeyConfig) -> anyhow::Result<()> {
    if config.keys.is_empty() {
        anyhow::bail!("ApiKey 插件必须包含至少一条 key 配置");
    }
    for item in &config.keys {
        if item.key.trim().is_empty() {
            anyhow::bail!("ApiKey 配置中的 key 不能为空");
        }
    }

    match &config.header_names {
        Some(header_names) => {
            for header_name in header_names {
                let _ = parse_header_name(header_name, "Header 名称")?;
            }
        }
        None => {
            for header_name in ["X-API-Key", "api-key"] {
                let _ = parse_header_name(header_name, "Header 名称")?;
            }
        }
    }

    if let Some(header_name) = config.inject_client_header.as_deref() {
        let _ = parse_header_name(header_name, "注入 Header 名称")?;
    }
    Ok(())
}

/// 从 JSON 参数反序列化并校验 ApiKey 配置。
///
/// # Errors
/// JSON 结构不合法或字段语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<ApiKeyConfig>(META.name, args)?;
    validate_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
