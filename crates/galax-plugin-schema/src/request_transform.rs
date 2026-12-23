//! RequestTransform 插件配置结构、展示元数据与纯配置校验。

use serde::Deserialize;

use crate::transform_ops::TransformOp;

/// 请求体最大处理大小默认值：2MB。
pub fn default_2mb() -> usize {
    2 * 1024 * 1024
}

/// 请求体转换插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct RequestTransformConfig {
    /// 字段操作列表，按顺序执行
    pub operations: Vec<TransformOp>,
    /// 请求体最大处理大小（字节），超过则拒绝请求，默认 2MB
    #[serde(default = "default_2mb")]
    pub max_body_size: usize,
    /// 可选：请求头级国密 SM4 加解密规则。
    #[serde(default)]
    pub sm4_headers: Vec<crate::transform_ops::Sm4HeaderTransformOp>,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "RequestTransform",
    title: "请求体转换 (RequestTransform)",
    description: "对下游 JSON 请求体执行字段级的增删修改与重命名，实现接口协议适配与参数映射。",
    category: "traffic",
};

/// 校验 RequestTransform 配置字段合法性（无副作用）。
pub fn validate_config_fields(config: &RequestTransformConfig) -> anyhow::Result<()> {
    if config.max_body_size == 0 {
        anyhow::bail!("max_body_size 不能为 0");
    }
    Ok(())
}

/// 从 JSON 参数反序列化配置并执行纯配置校验。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<RequestTransformConfig>(args)?;
    validate_config_fields(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
