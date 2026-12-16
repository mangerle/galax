use std::sync::Arc;

use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, StoreError};
use galax_model::PluginDefinition;

use super::{load_config_snapshot, vec_store};

/// 全局插件配置应用服务。
#[derive(Clone)]
pub(crate) struct PluginApplication {
    store: Arc<dyn ConfigRuntime>,
}

impl PluginApplication {
    pub(crate) fn new(store: Arc<dyn ConfigRuntime>) -> Self {
        Self { store }
    }

    pub(crate) async fn list_global(&self) -> anyhow::Result<Vec<PluginDefinition>> {
        Ok(load_config_snapshot(self.store.as_ref())
            .global_plugins
            .clone())
    }

    /// 启用或禁用单个全局插件配置。
    pub(crate) async fn update_global(
        &self,
        plugin_name: &str,
        plugin: Option<PluginDefinition>,
    ) -> ConfigStoreResult<()> {
        if let Some(def) = plugin {
            galax_plugin_schema::validate_plugin_config(&def.name, def.args.as_ref())
                .map_err(|error| StoreError::Validation(format!("插件配置无效: {error}")))?;
            vec_store(
                &self.store,
                ChangeMask::GLOBAL_PLUGINS,
                |c| &mut c.global_plugins,
                |p| &p.name,
            )
            .upsert(def)
            .await?;
            log::info!("成功更新全局插件 [{}]，enabled=true", plugin_name);
        } else {
            vec_store(
                &self.store,
                ChangeMask::GLOBAL_PLUGINS,
                |c| &mut c.global_plugins,
                |p| &p.name,
            )
            .delete_idempotent(plugin_name)
            .await?;
            log::info!("成功更新全局插件 [{}]，enabled=false", plugin_name);
        }
        Ok(())
    }
}
