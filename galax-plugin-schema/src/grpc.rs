//! gRPC 治理插件配置类型、展示元数据与纯配置校验。

use serde::Deserialize;
use serde_json::Value;

/// gRPC 流量治理插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct GrpcGovernanceConfig {
    /// 是否在网关侧将 gRPC 业务错误码转换为对应的 HTTP 错误状态码（默认 false，即保持原生 gRPC 透传）
    #[serde(default)]
    pub status_mapping: bool,

    /// 是否在访问日志与调试日志中详细记录 gRPC 状态码与业务错误详情（默认 true）
    #[serde(default = "crate::default_true")]
    pub log_details: bool,
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "GrpcGovernance",
    title: "gRPC 治理与状态感知 (GrpcGovernance)",
    description: "解析 grpc-timeout 收紧上游读超时、自动提取响应 Headers 与 Trailers 中的业务状态码并支持错误码映射。",
    category: "traffic",
};

/// 校验 gRPC 治理配置（当前仅由反序列化约束字段类型，无额外语义校验）。
///
/// # Errors
/// 当前实现不产生语义错误，保留统一校验入口供后续扩展。
pub fn validate_config(_config: &GrpcGovernanceConfig) -> anyhow::Result<()> {
    Ok(())
}

/// 从 JSON 参数反序列化并校验 GrpcGovernance 配置。
///
/// # Errors
/// JSON 结构不合法时返回中文解析错误。
pub fn validate_config_args(args: Option<&Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<GrpcGovernanceConfig>(META.name, args)?;
    validate_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
