use std::sync::Arc;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::PluginDefinition;

use super::load_config_snapshot;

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
        self.store
            .modify_all(Box::new(move |config| {
                if let Some(existing) = config
                    .global_plugins
                    .iter_mut()
                    .find(|item| item.name == plugin.name)
                {
                    *existing = plugin;
                } else {
                    config.global_plugins.push(plugin);
                }
                Ok(())
            }))
            .await?;
        log::info!("成功更新全局插件 [{}]，enabled=true", plugin_name);
        Ok(())
    }

    pub(crate) async fn delete(&self, plugin_name: &str) -> ConfigStoreResult<()> {
        let plugin_name_for_modify = plugin_name.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                config
                    .global_plugins
                    .retain(|plugin| plugin.name != plugin_name_for_modify);
                Ok(())
            }))
            .await?;
        log::info!("成功更新全局插件 [{}]，enabled=false", plugin_name);
        Ok(())
    }
}
