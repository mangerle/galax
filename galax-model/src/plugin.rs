use serde::{Deserialize, Serialize};

/// 插件配置定义，代表网关插件结构化参数。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginDefinition {
    /// 插件名称，例如 "StripPrefix"
    pub name: String,
    /// 插件参数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
    /// 优先级，数值越小越先执行。
    /// 全局插件可以默认为 -100，路由插件默认为 0。
    #[serde(default)]
    pub order: i32,
}
