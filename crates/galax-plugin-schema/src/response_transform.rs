//! ResponseTransform 插件配置结构、展示元数据与纯配置校验。

use serde::Deserialize;

use crate::transform_ops::TransformOp;

/// 同步 response_body_filter 内的默认安全处理上限。
pub const DEFAULT_SYNC_MAX_BODY_SIZE: usize = 64 * 1024;
/// 同步 JSON 转换允许配置的硬上限，超过时必须改用异步卸载方案。
pub const MAX_SYNC_BODY_SIZE: usize = 128 * 1024;

/// 默认触发转换的响应状态码列表 `[200]`。
pub fn default_200_status() -> Vec<u16> {
    vec![200]
}

/// 默认响应体最大处理大小（64KB）。
pub fn default_sync_max_body_size() -> usize {
    DEFAULT_SYNC_MAX_BODY_SIZE
}

/// 响应体转换失败时的容错策略 (BUG-5, 问题 16)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FailStrategy {
    #[default]
    Passthrough,
    #[serde(alias = "block_500")]
    Block500,
}

/// 响应体转换插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct ResponseTransformConfig {
    /// 字段操作列表，按顺序执行
    pub operations: Vec<TransformOp>,
    /// 触发转换的 HTTP 响应状态码列表，默认 [200]
    #[serde(default = "default_200_status")]
    pub status_codes: Vec<u16>,
    /// 响应体最大处理大小（字节），超过则截断停止转换，默认 64KB
    #[serde(default = "default_sync_max_body_size")]
    pub max_body_size: usize,
    /// 解析或序列化失败时的容错策略：Passthrough（透传原始响应）或 Block500（阻断响应体防止敏感数据泄露 BUG-5）
    #[serde(default)]
    pub fail_strategy: FailStrategy,
    /// 可选：响应头级国密 SM4 加解密规则。
    #[serde(default)]
    pub sm4_headers: Vec<crate::transform_ops::Sm4HeaderTransformOp>,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "ResponseTransform",
    title: "响应体转换 (ResponseTransform)",
    description: "对上游 JSON 响应体执行字段级脱敏、重构、增删与重命名，实现统一响应结构与敏感数据擦除。",
    category: "traffic",
};

/// 校验 ResponseTransform 配置字段合法性（无副作用）。
pub fn validate_config_fields(config: &ResponseTransformConfig) -> anyhow::Result<()> {
    if config.max_body_size == 0 {
        anyhow::bail!("max_body_size 不能为 0");
    }
    if config.max_body_size > MAX_SYNC_BODY_SIZE {
        anyhow::bail!(
            "ResponseTransform max_body_size({} 字节) 超过同步转换硬上限 {} 字节",
            config.max_body_size,
            MAX_SYNC_BODY_SIZE
        );
    }
    Ok(())
}

/// 从 JSON 参数反序列化配置并执行纯配置校验。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<ResponseTransformConfig>(args)?;
    validate_config_fields(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
