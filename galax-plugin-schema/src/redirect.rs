//! 协议重定向插件配置类型、展示元数据与纯配置校验。

use anyhow::anyhow;
use serde::Deserialize;
use serde_json::Value;

/// 协议重定向插件配置。
#[derive(Deserialize)]
pub struct RedirectConfig {
    pub status: Option<u16>,
    pub location: String,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "Redirect",
    title: "协议重定向 (Redirect)",
    description: "对特定的 HTTP 请求执行包含指定状态码的 URI 协议重定向跳转。",
    category: "traffic",
};

/// 校验重定向配置并解析最终生效的 3xx 状态码（缺省 302）。
///
/// # Errors
/// 状态码不在 300..=399 范围，或 Location 含 CR/LF 等非法 Header 字符时返回中文错误。
pub fn validate_redirect_config(config: &RedirectConfig) -> anyhow::Result<u16> {
    let status = config.status.unwrap_or(302);
    if !(300..=399).contains(&status) {
        return Err(anyhow!(
            "重定向状态码必须为 3xx 范围，例如 301, 302, 307, 308"
        ));
    }
    // 构建期校验 Location 为合法 Header 值:含 CR/LF 等控制字符的配置
    // 若留到运行期,响应头会被静默丢弃,重定向直接失效
    http::HeaderValue::from_str(&config.location)
        .map_err(|e| anyhow!("Location 头值非法(不能包含 CR/LF 等控制字符): {e}"))?;
    Ok(status)
}

/// 校验重定向插件的纯配置约束。
///
/// # Errors
/// 状态码非法或 Location 非法时返回中文错误。
pub fn validate_config(config: &RedirectConfig) -> anyhow::Result<()> {
    let _ = validate_redirect_config(config)?;
    Ok(())
}

/// 从 JSON 参数反序列化并校验 Redirect 配置。
///
/// # Errors
/// JSON 结构不合法或状态码、Location 校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<RedirectConfig>(META.name, args)?;
    validate_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
