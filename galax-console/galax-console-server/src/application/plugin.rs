use std::sync::Arc;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::PluginDefinition;

use super::{load_config_snapshot, vec_store};

/// 全局插件配置应用服务。
#[derive(Clone)]
pub(crate) struct GlobalPluginApplication {
    store: Arc<dyn ConfigStore>,
}

impl GlobalPluginApplication {
    pub(crate) fn new(store: Arc<dyn ConfigStore>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<PluginDefinition>> {
        Ok(load_config_snapshot(&self.store)
            .await?
            .global_plugins
            .clone())
    }

    pub(crate) async fn upsert(&self, plugin: PluginDefinition) -> ConfigStoreResult<()> {
        galax_plugin::factory::validate_plugin(&plugin)
            .map_err(|error| StoreError::Validation(format!("插件配置无效: {error:#}")))?;
        let plugin_name = plugin.name.clone();
        vec_store(&self.store, |c| &mut c.global_plugins, |p| &p.name)
            .upsert(plugin)
            .await?;
        log::info!("成功更新全局插件 [{}]，enabled=true", plugin_name);
        Ok(())
    }

    pub(crate) async fn delete(&self, plugin_name: &str) -> ConfigStoreResult<()> {
        vec_store(&self.store, |c| &mut c.global_plugins, |p| &p.name)
            .delete_idempotent(plugin_name)
            .await?;
        log::info!("成功更新全局插件 [{}]，enabled=false", plugin_name);
        Ok(())
    }
}
