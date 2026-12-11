use std::sync::Arc;

use anyhow::Result;
use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{PluginDefinition, RouteDefinition};

use super::load_config_snapshot;

/// 路由配置应用服务。
#[derive(Clone)]
pub(crate) struct RouteApplication {
    store: Arc<dyn ConfigStore>,
}

impl RouteApplication {
    pub(crate) fn new(store: Arc<dyn ConfigStore>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> Result<Vec<RouteDefinition>> {
        Ok(load_config_snapshot(&self.store).await?.routes.clone())
    }

    pub(crate) async fn create(&self, route: RouteDefinition) -> ConfigStoreResult<()> {
        let route_name = route.id.clone();
        self.store
            .modify_all(Box::new(move |config| {
                if config.routes.iter().any(|existing| existing.id == route.id) {
                    return Err(
                        StoreError::Conflict(format!("路由名称 [{}] 已存在", route.id)).into(),
                    );
                }
                config.routes.push(route);
                Ok(())
            }))
            .await?;
        log::info!("成功添加路由 [name={}]", route_name);
        Ok(())
    }

    pub(crate) async fn update(
        &self,
        route_id: &str,
        mut route: RouteDefinition,
    ) -> ConfigStoreResult<()> {
        let route_id_for_modify = route_id.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                let existing = config
                    .routes
                    .iter_mut()
                    .find(|item| item.id == route_id_for_modify)
                    .ok_or_else(|| {
                        StoreError::NotFound(format!("未找到要修改的路由: {}", route_id_for_modify))
                    })?;
                route.plugins = existing.plugins.clone();
                *existing = route;
                Ok(())
            }))
            .await?;
        log::info!("成功更新路由 [id={}]", route_id);
        Ok(())
    }

    pub(crate) async fn delete(&self, route_id: &str) -> ConfigStoreResult<()> {
        let route_id_for_modify = route_id.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                let before = config.routes.len();
                config
                    .routes
                    .retain(|route| route.id != route_id_for_modify);
                if config.routes.len() == before {
                    return Err(StoreError::NotFound(format!(
                        "未找到要删除的路由: {}",
                        route_id_for_modify
                    ))
                    .into());
                }
                Ok(())
            }))
            .await?;
        log::info!("成功删除路由 [id={}]", route_id);
        Ok(())
    }

    pub(crate) async fn plugins(&self, route_id: &str) -> ConfigStoreResult<Vec<PluginDefinition>> {
        let config = load_config_snapshot(&self.store)
            .await
            .map_err(|error| StoreError::from_anyhow("读取路由插件配置", error))?;
        config
            .routes
            .iter()
            .find(|route| route.id == route_id)
            .map(|route| route.plugins.clone())
            .ok_or_else(|| StoreError::NotFound(format!("未找到路由: {route_id}")))
    }

    pub(crate) async fn update_plugin(
        &self,
        route_id: &str,
        plugin_name: &str,
        plugin: Option<PluginDefinition>,
    ) -> ConfigStoreResult<()> {
        if let Some(def) = plugin.as_ref() {
            galax_plugin::factory::validate_plugin(def)
                .map_err(|error| StoreError::Validation(format!("插件配置无效: {error:#}")))?;
        }

        let route_id_for_modify = route_id.to_string();
        let plugin_name_for_modify = plugin_name.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                let route = config
                    .routes
                    .iter_mut()
                    .find(|item| item.id == route_id_for_modify)
                    .ok_or_else(|| {
                        StoreError::NotFound(format!("未找到路由: {route_id_for_modify}"))
                    })?;
                route
                    .plugins
                    .retain(|existing| existing.name != plugin_name_for_modify);
                if let Some(plugin) = plugin {
                    route.plugins.push(plugin);
                }
                Ok(())
            }))
            .await?;
        log::info!("成功更新路由 [id={}] 的插件配置", route_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use galax_config::{ConfigStore, FileConfigStore};
    use tempfile::{TempDir, tempdir};

    use super::*;

    fn test_store() -> (TempDir, Arc<dyn ConfigStore>) {
        let directory = tempdir().expect("临时目录应创建成功");
        let path = directory.path().join("gateway-dynamic.yaml");
        fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let store = Arc::new(FileConfigStore::new(path).expect("测试配置仓库应创建成功"));
        (directory, store)
    }

    #[tokio::test]
    async fn route_application_preserves_atomic_crud_contract() {
        let (_directory, store) = test_store();
        let application = RouteApplication::new(store);
        let route = RouteDefinition::new("orders", "lb://order-service");

        application
            .create(route.clone())
            .await
            .expect("创建路由应成功");
        assert_eq!(application.list().await.expect("读取路由应成功").len(), 1);
        assert!(matches!(
            application.create(route).await,
            Err(StoreError::Conflict(_))
        ));

        let mut updated = RouteDefinition::new("orders", "lb://order-service-v2");
        updated.plugins.push(galax_model::PluginDefinition {
            name: "RequestId".to_string(),
            args: None,
            order: 0,
        });
        application
            .update("orders", updated.clone())
            .await
            .expect("更新路由应成功");
        let listed = application.list().await.expect("读取更新后路由应成功");
        assert_eq!(listed[0].uri, "lb://order-service-v2");
        assert!(listed[0].plugins.is_empty(), "更新接口不得覆盖插件列表");

        application.delete("orders").await.expect("删除路由应成功");
        assert!(application.list().await.expect("读取路由应成功").is_empty());
    }
}
