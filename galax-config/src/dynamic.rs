use anyhow::{Context, Result};
pub use galax_common::{
    AdminConfig, CertificateConfig, DomainConfig, DynamicConfig, HealthCheckConfig, HttpsMode,
    McpGlobalConfig, McpServiceConfig, OpenapiConfig, OpenapiLocation, RouteDefinition,
    RuntimeConfig, ServiceConfig, UpstreamProtocol,
};

/// 从 YAML 字符串反序列化 [`DynamicConfig`] 并做语义校验。
///
/// 校验规则([`DynamicConfig::validate`])是 `galax-common` 中 `DynamicConfig` 的 inherent
/// method,供各 [`ConfigStore`](crate::store::ConfigStore) 后端的写路径复用。
/// 本函数因依赖 `serde_yaml` 反序列化,留在 `galax-config`(配置语义层),不下沉到
/// `galax-common`--避免基础类型 crate 引入 `serde_yaml` 依赖。
pub fn parse_dynamic_config(content: &str) -> Result<DynamicConfig> {
    let mut config: DynamicConfig =
        serde_yaml::from_str(content).context("解析动态配置内容失败")?;
    // 发现源 id 可缺失(与启动配置 discovery 段同契约,见 docs):validate 前先
    // ensure_id 兜底生成,否则同一份「省略 id 的源」在启动段可加载、在动态配置
    // 里却被「发现源 id 不能为空」拒绝,两条配置层行为分叉。
    for src in config.discovery_sources.iter_mut() {
        src.ensure_id();
    }
    config.validate()?;
    Ok(config)
}
