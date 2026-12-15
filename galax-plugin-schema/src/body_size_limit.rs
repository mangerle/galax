//! Body 大小限制插件配置类型、展示元数据与纯配置校验。

use serde::Deserialize;
use serde_json::Value;

/// Body 大小限制插件配置。
#[derive(Deserialize)]
pub struct BodySizeLimitConfig {
    /// 请求体最大字节数,可选(None 表示不限)。
    #[serde(default)]
    pub max_request_size: Option<u64>,
    /// 响应体最大字节数,可选(None 表示不限)。
    #[serde(default)]
    pub max_response_size: Option<u64>,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "BodySizeLimit",
    title: "Body 大小限制 (BodySizeLimit)",
    description: "流式累计请求体与响应体字节数，超出限额即截断。支持 chunked 请求体，防大 body 滥用与 OOM。",
    category: "security",
};

/// 校验 Body 大小限制配置（当前仅由反序列化约束字段类型，无额外语义校验）。
///
/// # Errors
/// 当前实现不产生语义错误，保留统一校验入口供后续扩展。
pub fn validate_config(_config: &BodySizeLimitConfig) -> anyhow::Result<()> {
    Ok(())
}

/// 从 JSON 参数反序列化并校验 BodySizeLimit 配置。
///
/// # Errors
/// JSON 结构不合法时返回中文解析错误。
pub fn validate_config_args(args: Option<&Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<BodySizeLimitConfig>(META.name, args)?;
    validate_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
