//! 调试响应头注入插件配置类型、展示元数据与纯配置校验。

use std::str::FromStr;

use anyhow::anyhow;
use http::header::HeaderName;
use serde::Deserialize;
use serde_json::Value;

fn default_trigger_header() -> String {
    "X-Debug".to_string()
}

fn default_false() -> bool {
    false
}

/// 调试响应头注入插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct DebugHeadersConfig {
    /// 触发调试头注入的请求头名称，默认 "X-Debug"
    #[serde(default = "default_trigger_header")]
    pub trigger_header: String,
    /// 触发所需的 Header 预期值，如为 None 则只要存在该 Header 即可触发（例如 "true" 或内部鉴权Token）
    pub trigger_value: Option<String>,
    /// 是否注入路由 ID (X-Debug-Route-Id)，默认 true
    #[serde(default = "crate::default_true")]
    pub include_route_id: bool,
    /// 是否注入已匹配命中的插件列表 (X-Debug-Plugins)，默认 true
    #[serde(default = "crate::default_true")]
    pub include_plugins: bool,
    /// 是否注入上游后端地址 (X-Debug-Upstream)，默认 true
    #[serde(default = "crate::default_true")]
    pub include_upstream: bool,
    /// 是否注入网关总处理耗时 (X-Debug-Duration-Ms)，默认 true
    #[serde(default = "crate::default_true")]
    pub include_duration: bool,
    /// 是否注入网关实例节点名 (X-Debug-Node)，默认 false
    #[serde(default = "default_false")]
    pub include_node: bool,
    /// 静态节点名称或自定义标识
    pub node_name: Option<String>,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "DebugHeaders",
    title: "调试响应头注入 (DebugHeaders)",
    description: "当请求携带指定的调试请求头时，在响应头注入网关路由 ID、命中插件、处理耗时与上游等调试诊断元数据。",
    category: "traffic",
};

/// 校验并预编译 `trigger_header` 为 `HeaderName`。
///
/// # Errors
/// 触发头为空或不是合法的 HTTP Header 名称时返回中文错误。
pub fn compile_trigger_header(config: &DebugHeadersConfig) -> anyhow::Result<HeaderName> {
    let trimmed = config.trigger_header.trim();
    if trimmed.is_empty() {
        anyhow::bail!("DebugHeaders 插件 trigger_header 不能为空");
    }
    HeaderName::from_str(trimmed)
        .map_err(|e| anyhow!("DebugHeaders trigger_header [{}] 非法: {}", trimmed, e))
}

/// 校验调试响应头插件的配置约束。
///
/// # Errors
/// `trigger_header` 为空或非法时返回中文错误。
pub fn validate_config(config: &DebugHeadersConfig) -> anyhow::Result<()> {
    let _ = compile_trigger_header(config)?;
    Ok(())
}

/// 从 JSON 参数反序列化并校验 DebugHeaders 配置。
///
/// # Errors
/// JSON 结构不合法或触发头配置非法时返回中文错误。
pub fn validate_config_args(args: Option<&Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<DebugHeadersConfig>(META.name, args)?;
    validate_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
