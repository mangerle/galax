//! 控制台宿主能力适配：向管理服务端注入数据面插件元数据与配置校验能力。

use std::sync::{Arc, OnceLock};

use galax_console_contracts::{PluginCatalog, PluginMetaInfo};
use galax_model::PluginDefinition;

/// 基于网关插件注册表的能力实现。
pub(crate) struct GatewayPluginCatalog;

impl PluginCatalog for GatewayPluginCatalog {
    fn plugin_metas(&self) -> Arc<[PluginMetaInfo]> {
        static METAS: OnceLock<Arc<[PluginMetaInfo]>> = OnceLock::new();
        Arc::clone(METAS.get_or_init(|| {
            galax_plugin::all_plugin_metas()
                .iter()
                .map(|meta| PluginMetaInfo {
                    name: meta.name.to_string(),
                    title: meta.title.to_string(),
                    description: meta.description.to_string(),
                    category: meta.category.to_string(),
                })
                .collect::<Vec<_>>()
                .into()
        }))
    }

    fn validate_plugin(&self, definition: &PluginDefinition) -> anyhow::Result<()> {
        galax_plugin::factory::validate_plugin(definition)
            .map_err(|error| anyhow::anyhow!("{error:#}"))
    }
}
