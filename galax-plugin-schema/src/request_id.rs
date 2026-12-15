//! 链路唯一标识插件配置类型、展示元数据与纯配置校验。

use std::str::FromStr;

use http::header::HeaderName;
use serde::Deserialize;
use serde_json::Value;

/// 支持的请求 ID 生成算法
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IdAlgorithm {
    /// 标准 UUID v4（格式如：550e8400-e29b-41d4-a716-446655440000）
    #[default]
    Uuid,
    /// UUID v4 无横杠短格式（格式如：550e8400e29b41d4a716446655440000）
    ShortUuid,
}

/// 请求 ID 插件配置。
#[derive(Deserialize)]
pub struct RequestIdConfig {
    /// 请求 ID 所使用的 HTTP 头名称，默认为 "X-Request-ID"
    pub header_name: Option<String>,
    /// ID 生成算法，可选 "uuid"（含横杠）或 "short_uuid"（无横杠），默认 "uuid"
    pub algorithm: Option<IdAlgorithm>,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "RequestId",
    title: "链路唯一标识 (RequestId)",
    description: "网关自动为每个传入的 HTTP 请求生成并注入链路唯一跟踪的 Request-ID 头。",
    category: "security",
};

/// 校验请求 ID 配置中的 Header 名称合法性（缺省使用 `X-Request-ID`）。
///
/// # Errors
/// Header 名称非法时返回对应解析错误。
pub fn validate_config(config: &RequestIdConfig) -> anyhow::Result<()> {
    let header_name = config.header_name.as_deref().unwrap_or("X-Request-ID");
    let _ = HeaderName::from_str(header_name)?;
    Ok(())
}

/// 从 JSON 参数反序列化并校验 RequestId 配置。
///
/// # Errors
/// JSON 结构不合法或 Header 名称非法时返回中文错误。
pub fn validate_config_args(args: Option<&Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<RequestIdConfig>(META.name, args)?;
    validate_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
