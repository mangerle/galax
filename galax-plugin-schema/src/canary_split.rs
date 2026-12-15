//! CanarySplit 插件配置类型、展示元数据与纯配置校验模块。

use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

/// CanarySplit 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "CanarySplit",
    title: "金丝雀按比例切流 (CanarySplit)",
    description: "零 Header 依赖，纯粹按权重百分比进行新老物理节点的概率切流，包含目标节点全灭自动无缝降级与极值短路优化。",
    category: "traffic",
};

/// 金丝雀按比例切流插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct CanarySplitConfig {
    /// 上游物理节点 metadata 中的匹配 Key (默认 "version")
    #[serde(default = "CanarySplitConfig::default_meta_key")]
    pub meta_key: String,

    /// 灰度目标节点的元数据属性值 (如 "2.0.0" 或 "canary")
    pub meta_value: String,

    /// 切入灰度目标节点的概率百分比 (0.0 ~ 100.0)
    pub weight: f64,

    /// 当目标灰度节点全灭 (0 实例) 时，是否自动降级回退到老节点 (默认 true)
    #[serde(default = "crate::default_true")]
    pub auto_fallback: bool,
}

impl CanarySplitConfig {
    /// 默认上游物理节点 metadata 匹配 Key。
    pub fn default_meta_key() -> String {
        "version".to_string()
    }
}

/// 校验金丝雀切流配置合法性（无副作用）。
///
/// # Errors
/// 权重不在 `[0.0, 100.0]` 范围内时返回中文错误。
pub fn validate_canary_split_config(config: &CanarySplitConfig) -> anyhow::Result<()> {
    if !(0.0..=100.0).contains(&config.weight) {
        anyhow::bail!(
            "CanarySplit weight 必须在 [0.0, 100.0] 范围内，当前: {}",
            config.weight
        );
    }
    Ok(())
}

/// 从 JSON 参数解析并校验 CanarySplit 插件配置。
///
/// # Errors
/// JSON 结构不符合配置 Schema 或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: CanarySplitConfig = parse_plugin_config(META.name, args)?;
    validate_canary_split_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
