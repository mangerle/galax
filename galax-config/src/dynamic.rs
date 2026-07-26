use anyhow::{Context, Result};
pub use galax_common::{
    CertificateConfig, DomainConfig, DynamicConfig, HealthCheckConfig, HttpsMode, McpGlobalConfig,
    McpServiceConfig, OpenapiConfig, OpenapiLocation, RouteDefinition, ServiceConfig,
    UpstreamProtocol,
};

/// 从 YAML 字符串反序列化 [`DynamicConfig`] 并做语义校验。
///
/// 校验规则([`DynamicConfig::validate`])是 `galax-common` 中 `DynamicConfig` 的 inherent
/// method,供各 [`ConfigStore`](galax_common::ConfigStore) 后端的写路径复用。
/// 本函数因依赖 `serde_yaml` 反序列化,留在 `galax-config`(配置语义层),不下沉到
/// `galax-common`--避免基础类型 crate 引入 `serde_yaml` 依赖。
pub fn parse_dynamic_config(content: &str) -> Result<DynamicConfig> {
    let config: DynamicConfig =
        serde_yaml::from_str(content).context("解析动态配置内容失败")?;
    config.validate().context("动态配置语义校验失败")?;
    Ok(config)
}
