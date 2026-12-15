//! 插件配置校验与元数据展示契约。
//!
//! 管理服务端不直接依赖数据面插件实现（后者依赖 Pingora 代理运行时），
//! 由宿主进程（网关或嵌入式适配层）注入具备校验与元数据能力的具体实现。

use std::sync::Arc;

use galax_model::PluginDefinition;
use serde::{Deserialize, Serialize};

/// 内置插件展示元数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginMetaInfo {
    pub name: String,
    pub title: String,
    pub description: String,
    pub category: String,
}

/// 宿主提供的插件能力抽象。
pub trait PluginCatalog: Send + Sync {
    /// 返回全部内置插件元数据（实现方应缓存结果并廉价返回）。
    fn plugin_metas(&self) -> Arc<[PluginMetaInfo]>;

    /// 校验插件配置定义是否合法（未知插件、配置解析失败或语义校验失败）。
    fn validate_plugin(&self, definition: &PluginDefinition) -> anyhow::Result<()>;
}
