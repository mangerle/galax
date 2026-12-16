//! Cors 插件配置类型、展示元数据与纯配置校验。

use http::HeaderValue;
use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

/// Cors 插件配置。
#[derive(Deserialize)]
pub struct CorsConfig {
    pub allow_origins: Vec<String>,
    pub allow_methods: Vec<String>,
    pub allow_headers: Vec<String>,
    pub allow_credentials: Option<bool>,
    pub max_age: Option<u32>,
}

/// 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "Cors",
    title: "跨域配置 (Cors)",
    description: "为特定的路由或全局服务统一配置跨域资源共享 (CORS) 头访问规则。",
    category: "security",
};

/// 校验 Cors 配置合法性。
///
/// # Errors
/// `allow_origins` 含通配符 `*` 且同时开启 `allow_credentials`，或
/// `allow_methods` / `allow_headers` 包含非法 Header 值时返回中文错误。
pub fn validate_cors_config(config: &CorsConfig) -> anyhow::Result<()> {
    // `*` 与 allow_credentials 是危险组合:resolve_allowed_origin 会把任意 Origin
    // 原样回显并携带 Access-Control-Allow-Credentials: true(规范禁止通配符+凭据,
    // 只能回显具体 origin),等于任何站点都能带凭据读取网关响应——cookie/JWT 类
    // 跨域 API 直接暴露。构建期拒绝,要求运维显式枚举来源域名。
    if config.allow_credentials == Some(true) && config.allow_origins.iter().any(|o| o == "*") {
        anyhow::bail!(
            "Cors 插件配置非法:allow_origins 含通配符 * 时不允许同时开启 allow_credentials,请显式枚举来源域名"
        );
    }
    for (label, values) in [
        ("allow_methods", &config.allow_methods),
        ("allow_headers", &config.allow_headers),
    ] {
        for value in values {
            HeaderValue::from_str(value).map_err(|error| {
                anyhow::anyhow!(
                    "Cors 插件配置非法:{label} 中的值 [{}] 不是合法 Header 值: {}",
                    value,
                    error
                )
            })?;
        }
    }
    Ok(())
}

/// 从 JSON 参数反序列化并校验 Cors 配置。
///
/// # Errors
/// 配置反序列化失败或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: CorsConfig = parse_plugin_config::<CorsConfig>(args)?;
    validate_cors_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
