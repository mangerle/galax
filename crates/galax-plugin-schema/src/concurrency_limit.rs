//! ConcurrencyLimit 插件配置结构、展示元数据与纯配置校验。

use serde::Deserialize;

/// 超限拒绝状态码默认值。
pub fn default_503() -> u16 {
    503
}

/// 超限拒绝消息默认值。
pub fn default_concurrency_reject_msg() -> String {
    "Service Unavailable: concurrency limit exceeded".to_string()
}

/// 并发限制维度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyKeyType {
    #[default]
    Global,
    Ip,
}

/// 并发限制插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct ConcurrencyLimitConfig {
    /// 最大并发在途请求数
    pub max_concurrency: usize,
    /// 并发限制维度：Global（全局）或 Ip（按客户端真实 IP）
    #[serde(default)]
    pub key_type: ConcurrencyKeyType,
    /// 是否信任 X-Forwarded-For 与 X-Real-IP 等代理头（SEC-4），默认 false
    #[serde(default)]
    pub trust_x_forwarded_for: bool,
    /// 可信反向代理 IP/CIDR 列表；开启 `trust_x_forwarded_for` 时必填且非空
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
    /// 超出并发限制时的拒绝状态码，默认 503
    #[serde(default = "default_503")]
    pub reject_status: u16,
    /// 超出并发限制时的拒绝消息
    #[serde(default = "default_concurrency_reject_msg")]
    pub reject_message: String,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "ConcurrencyLimit",
    title: "并发限制 (ConcurrencyLimit)",
    description: "限制同一时刻网关处理中的在途并发请求数，支持全局和客户端 IP 两种维度，超限快速失败保护后端。",
    category: "traffic",
};

/// 校验并发限制配置字段合法性（无副作用，供构建、热更新与预检复用）。
pub fn validate_config_fields(config: &ConcurrencyLimitConfig) -> anyhow::Result<()> {
    if config.max_concurrency == 0 {
        anyhow::bail!("max_concurrency 必须大于 0");
    }
    if !(400..=599).contains(&config.reject_status) {
        anyhow::bail!("reject_status 必须在 400..=599 之间");
    }
    let _ = crate::ip_pattern::parse_trusted_proxies(
        config.trust_x_forwarded_for,
        &config.trusted_proxies,
    )?;
    Ok(())
}

/// 从 JSON 参数反序列化配置并执行纯配置校验。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<ConcurrencyLimitConfig>(args)?;
    validate_config_fields(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
