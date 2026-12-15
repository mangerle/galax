use std::sync::Arc;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_console_contracts::PluginCatalog;
use galax_model::{PluginDefinition, RouteDefinition, validate_route_entity};

use super::{load_config_snapshot, vec_store};

/// 路由与路由级插件配置应用服务。
#[derive(Clone)]
pub(crate) struct RouteApplication {
    store: Arc<dyn ConfigStore>,
    plugin_catalog: Arc<dyn PluginCatalog>,
}

impl RouteApplication {
    pub(crate) fn new(store: Arc<dyn ConfigStore>, plugin_catalog: Arc<dyn PluginCatalog>) -> Self {
        Self {
            store,
            plugin_catalog,
        }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<RouteDefinition>> {
        Ok(load_config_snapshot(&self.store).await?.routes.clone())
    }

    pub(crate) async fn get(&self, route_id: &str) -> ConfigStoreResult<RouteDefinition> {
        let config = load_config_snapshot(&self.store)
            .await
            .map_err(|error| StoreError::from_anyhow("读取路由配置", error))?;
        config
            .routes
            .iter()
            .find(|route| route.id == route_id)
            .cloned()
            .ok_or_else(|| StoreError::NotFound(format!("未找到路由: {route_id}")))
    }

    /// 校验并严格新建单条路由（重复 ID 返回冲突）。
    pub(crate) async fn create(&self, route: RouteDefinition) -> ConfigStoreResult<()> {
        validate_route_entity(&route)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;
        let route_name = route.id.clone();
        vec_store(&self.store, |c| &mut c.routes, |r| &r.id)
            .create(route, "路由名称")
            .await?;
        log::info!("成功添加路由 [name={}]", route_name);
        Ok(())
    }

    /// 严格更新单条路由，保留既有 `plugins` 列表不被覆盖。
    pub(crate) async fn update(
        &self,
        route_id: &str,
        mut route: RouteDefinition,
    ) -> ConfigStoreResult<()> {
        validate_route_entity(&route)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;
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

    /// 严格删除单条路由。
    pub(crate) async fn delete(&self, route_id: &str) -> ConfigStoreResult<()> {
        vec_store(&self.store, |c| &mut c.routes, |r| &r.id)
            .delete_strict(route_id, "未找到要删除的路由")
            .await?;
        log::info!("成功删除路由 [id={}]", route_id);
        Ok(())
    }

    /// 启用或禁用指定路由的单个插件配置。
    pub(crate) async fn update_plugin(
        &self,
        route_id: &str,
        plugin_name: &str,
        plugin: Option<PluginDefinition>,
    ) -> ConfigStoreResult<()> {
        if let Some(def) = plugin.as_ref() {
            self.plugin_catalog
                .validate_plugin(def)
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
        log::info!(
            "成功更新路由 [id={}] 的插件 [{}] 配置",
            route_id,
            plugin_name
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use galax_config::FileConfigStore;
    use galax_console_contracts::PluginMetaInfo;
    use tempfile::{TempDir, tempdir};

    use super::*;

    struct TestPluginCatalog;

    impl PluginCatalog for TestPluginCatalog {
        fn plugin_metas(&self) -> Arc<[PluginMetaInfo]> {
            Arc::from([])
        }

        fn validate_plugin(
            &self,
            _definition: &galax_model::PluginDefinition,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn test_route_app() -> (TempDir, RouteApplication) {
        let directory = tempdir().expect("临时目录应创建成功");
        let path = directory.path().join("gateway-dynamic.yaml");
        fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let store: Arc<dyn ConfigStore> =
            Arc::new(FileConfigStore::new(path).expect("测试配置仓库应创建成功"));
        (
            directory,
            RouteApplication::new(store, Arc::new(TestPluginCatalog)),
        )
    }

    #[tokio::test]
    async fn route_crud_preserves_atomic_contract() {
        let (_directory, app) = test_route_app();
        let route = RouteDefinition::new("orders", "lb://order-service");

        app.create(route.clone()).await.expect("创建路由应成功");
        assert_eq!(app.list().await.expect("读取路由应成功").len(), 1);
        assert!(matches!(
            app.create(route).await,
            Err(StoreError::Conflict(_))
        ));

        let mut updated = RouteDefinition::new("orders", "lb://order-service-v2");
        updated.plugins.push(PluginDefinition {
            name: "RequestId".to_string(),
            args: None,
            order: 0,
        });
        app.update("orders", updated).await.expect("更新路由应成功");
        let listed = app.list().await.expect("读取更新后路由应成功");
        assert_eq!(listed[0].uri, "lb://order-service-v2");
        assert!(listed[0].plugins.is_empty(), "更新接口不得覆盖插件列表");

        app.delete("orders").await.expect("删除路由应成功");
        assert!(app.list().await.expect("读取路由应成功").is_empty());

        let invalid = RouteDefinition::new("bad-scheme", "ftp://127.0.0.1:21");
        assert!(matches!(
            app.create(invalid).await,
            Err(StoreError::Validation(_))
        ));
    }
}
