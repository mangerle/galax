use galax_model::DynamicConfig;

/// 从 YAML 字符串反序列化 [`DynamicConfig`] 并做语义校验。
///
/// 实现委托至配置仓库统一编解码辅助 `contracts::codec::parse_yaml_config`，
/// 确保启动迁移、控制台与各配置后端使用完全一致的解析与校验规则。
pub fn parse_dynamic_config(content: &str) -> anyhow::Result<DynamicConfig> {
    crate::store::contracts::codec::parse_yaml_config(content)
}
