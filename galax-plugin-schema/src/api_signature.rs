//! API 签名校验插件配置类型、展示元数据与纯配置校验。

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

/// 声明 `X-Body-Sha256` 时请求体的默认缓冲上限（10MiB）：摘要校验通过前不转发任何块,
/// 请求体需整体驻留内存,必须设上限防高并发 OOM(超限直接 413 拒绝;路由侧
/// BodySizeLimit 插件可在本插件之前按需限制更小的总大小,或通过 `max_body_buffer_bytes` 调整)。
pub const BODY_BUFFER_LIMIT: usize = 10 * 1024 * 1024;

/// API 签名校验插件配置。
#[derive(Deserialize)]
pub struct ApiSignatureConfig {
    pub clock_skew_seconds: Option<u64>,
    pub app_secrets: HashMap<String, String>,
    /// 是否强制带 body 的方法(POST/PUT/PATCH/DELETE)必须携带 `X-Body-Sha256`。
    /// 默认 `false`:请求体摘要是可选的签名材料,客户端不声明时 body 不在签名覆盖
    /// 范围内,可被篡改后重放。对写接口建议开启,使请求体纳入完整性保护。
    pub require_body_sha256: Option<bool>,
    /// 声明 `X-Body-Sha256` 时请求体的缓冲上限(字节),默认 10MiB。摘要校验
    /// 通过前请求体需整体驻留内存,按部署内存预算调小可收紧该占用面。
    pub max_body_buffer_bytes: Option<u64>,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "ApiSignature",
    title: "API 签名校验 (ApiSignature)",
    description: "针对客户端请求携带的签名及时间戳进行完整性与合法性校验。",
    category: "auth",
};

/// 校验 API 签名插件配置（当前仅由反序列化约束字段类型，无额外语义校验）。
///
/// # Errors
/// 当前实现不产生语义错误，保留统一校验入口供后续扩展。
pub fn validate_config(_config: &ApiSignatureConfig) -> anyhow::Result<()> {
    Ok(())
}

/// 从 JSON 参数反序列化并校验 ApiSignature 配置。
///
/// # Errors
/// JSON 结构不合法时返回中文解析错误。
pub fn validate_config_args(args: Option<&Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<ApiSignatureConfig>(META.name, args)?;
    validate_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
