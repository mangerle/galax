use std::sync::Arc;

use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, StoreError};
use galax_model::{StaticSiteConfig, UpstreamTarget, validate_static_site_entity};

use super::{load_config_snapshot, vec_store};

/// 静态资源站点配置应用服务。
///
/// 收口静态站点的严格 CRUD 语义、实体校验与删除前的路由引用保护：
/// `root` 指向宿主机任意目录，属于敏感基础设施配置，完整 CRUD 仅通过管理端
/// admin 路由暴露；普通用户仅可读取站点名称列表用于路由目标选择。
#[derive(Clone)]
pub(crate) struct StaticSiteApplication {
    store: Arc<dyn ConfigRuntime>,
}

impl StaticSiteApplication {
    pub(crate) fn new(store: Arc<dyn ConfigRuntime>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<StaticSiteConfig>> {
        Ok(load_config_snapshot(self.store.as_ref())
            .static_sites
            .clone())
    }

    /// 仅返回站点 ID 列表，供路由编辑表单选择 `static://<site-id>` 目标。
    pub(crate) async fn list_names(&self) -> anyhow::Result<Vec<String>> {
        let config = load_config_snapshot(self.store.as_ref());
        Ok(config
            .static_sites
            .iter()
            .map(|site| site.id.clone())
            .collect())
    }

    /// 校验并严格新建单个静态站点（重复 ID 返回冲突）。
    pub(crate) async fn create(&self, site: StaticSiteConfig) -> ConfigStoreResult<()> {
        validate_static_site_entity(&site)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;
        let site_id = site.id.clone();
        vec_store(
            &self.store,
            ChangeMask::STATIC_SITES,
            |c| &mut c.static_sites,
            |s| &s.id,
        )
        .create(site, "静态站点 ID")
        .await?;
        log::info!("成功添加静态站点 [id={}]", site_id);
        Ok(())
    }

    /// 严格更新单个静态站点（目标不存在返回 404，禁止修改站点 ID）。
    pub(crate) async fn update(
        &self,
        site_id: &str,
        site: StaticSiteConfig,
    ) -> ConfigStoreResult<()> {
        if site.id != site_id {
            return Err(StoreError::Validation(format!(
                "静态站点 ID 不可修改:路径 [{}] 与请求体 id [{}] 不一致,改名请删除后重建",
                site_id, site.id
            )));
        }
        validate_static_site_entity(&site)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;
        let site_id_for_modify = site_id.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::STATIC_SITES,
                Box::new(move |config| {
                    let existing = config
                        .static_sites
                        .iter_mut()
                        .find(|item| item.id == site_id_for_modify)
                        .ok_or_else(|| {
                            StoreError::NotFound(format!(
                                "未找到要修改的静态站点: {site_id_for_modify}"
                            ))
                        })?;
                    *existing = site;
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功更新静态站点 [id={}]", site_id);
        Ok(())
    }

    /// 严格删除单个静态站点，若仍被任意路由引用则拒绝删除。
    pub(crate) async fn delete(&self, site_id: &str) -> ConfigStoreResult<()> {
        let target_id = site_id.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::STATIC_SITES,
                Box::new(move |config| {
                    if let Some(route) = config.routes.iter().find(|route| {
                        matches!(
                            UpstreamTarget::parse(&route.uri),
                            UpstreamTarget::Static { site_id }
                                if site_id.as_str() == target_id.as_str()
                        )
                    }) {
                        return Err(StoreError::Conflict(format!(
                            "静态站点 [{}] 正在被路由 [{}] 引用，请先解绑后再删除",
                            target_id, route.id
                        ))
                        .into());
                    }
                    let before = config.static_sites.len();
                    config.static_sites.retain(|item| item.id != target_id);
                    if config.static_sites.len() == before {
                        return Err(StoreError::NotFound(format!(
                            "未找到要删除的静态站点: {target_id}"
                        ))
                        .into());
                    }
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功删除静态站点 [id={}]", site_id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::test_support::cached_file_store;
    use galax_model::{RouteDefinition, RuntimeConfig};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::application::RouteApplication;

    async fn test_static_site_apps() -> (TempDir, StaticSiteApplication, RouteApplication) {
        let directory = tempdir().expect("临时目录应创建成功");
        let path = directory.path().join("gateway-dynamic.yaml");
        fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let store = cached_file_store(&path).await;
        (
            directory,
            StaticSiteApplication::new(store.clone()),
            RouteApplication::new(store),
        )
    }

    fn site(id: &str, root: &str) -> StaticSiteConfig {
        StaticSiteConfig {
            id: id.to_string(),
            root: root.to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn static_site_crud_and_reference_guard() {
        let (_directory, app, route_app) = test_static_site_apps().await;

        app.create(site("web", "./dist"))
            .await
            .expect("创建静态站点应成功");
        assert_eq!(app.list().await.expect("读取静态站点应成功").len(), 1);
        assert_eq!(
            app.list_names().await.expect("读取站点名称列表应成功"),
            vec!["web".to_string()]
        );
        assert!(matches!(
            app.create(site("web", "./other")).await,
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            app.create(site("bad", "/")).await,
            Err(StoreError::Validation(_))
        ));

        app.update("web", site("web", "./dist-v2"))
            .await
            .expect("更新静态站点应成功");
        let listed = app.list().await.expect("读取更新后静态站点应成功");
        assert_eq!(listed[0].root, "./dist-v2");
        assert!(
            matches!(
                app.update("web", site("renamed", "./dist-v2")).await,
                Err(StoreError::Validation(_))
            ),
            "应用服务层必须禁止通过更新接口修改站点 ID"
        );
        let still_web = app.list().await.expect("读取静态站点应成功");
        assert_eq!(still_web[0].id, "web", "拒绝改名后原站点不得被修改");

        route_app
            .create(RouteDefinition::new("front", "static://web"))
            .await
            .expect("引用已存在静态站点的路由应创建成功");
        assert!(matches!(
            app.delete("web").await,
            Err(StoreError::Conflict(_))
        ));
        assert!(
            matches!(app.delete("absent").await, Err(StoreError::NotFound(_))),
            "删除不存在的站点应返回 NotFound"
        );

        route_app.delete("front").await.expect("删除引用路由应成功");
        app.delete("web").await.expect("解除引用后删除应成功");
        assert!(app.list().await.expect("读取静态站点应成功").is_empty());
    }

    #[test]
    fn runtime_config_serializes_static_sites_section() {
        let config = RuntimeConfig {
            static_sites: vec![site("web", "./dist")],
            ..Default::default()
        };
        let value = serde_json::to_value(&config).expect("序列化运行配置应成功");
        assert_eq!(value["static_sites"][0]["id"], "web");
        assert_eq!(value["static_sites"][0]["root"], "./dist");
        assert_eq!(value["static_sites"][0]["index"], "index.html");
    }
}
