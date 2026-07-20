use anyhow::{Context, Result};
pub use galax_common::{
    CertificateConfig, DomainConfig, DynamicConfig, HealthCheckConfig, HttpsMode, McpGlobalConfig,
    McpServiceConfig, OpenapiConfig, OpenapiLocation, RouteDefinition, ServiceConfig,
    UpstreamProtocol,
};

/// [`DynamicConfig`] 的解析扩展。
///
/// 语义校验逻辑([`DynamicConfig::validate`])已下沉为 galax-common 中的 inherent method
/// (供 [`galax_common::ConfigStore`] 的写路径复用),本 trait 保留为委托 + re-export,
/// 避免现有 `DynamicConfig::parse_yaml` / `config.validate()` 调用处中断。
pub trait DynamicConfigExt {
    fn parse_yaml(content: &str) -> Result<Self>
    where
        Self: Sized;
    fn validate(&self) -> Result<()>;
}

impl DynamicConfigExt for DynamicConfig {
    /// 从 YAML 字符串反序列化并做语义校验。
    fn parse_yaml(content: &str) -> Result<Self> {
        let config: DynamicConfig =
            serde_yaml::from_str(content).context("解析动态配置内容失败")?;
        config.validate().context("动态配置语义校验失败")?;
        Ok(config)
    }

    /// 委托给 galax-common 中的 inherent method(校验规则的唯一实现)。
    fn validate(&self) -> Result<()> {
        DynamicConfig::validate(self)
    }
}
