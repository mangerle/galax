use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, Query, State},
};
use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{PluginDefinition, RouteDefinition, validate_route_entity};
use std::sync::Arc;

use crate::application::vec_store;
use crate::service::AppState;

/// 校验并新建单条路由（直接由 handler 与单测共用，替代冗余的 `RouteApplication` 薄包装）。
async fn create_route_in_store(
    store: &Arc<dyn ConfigStore>,
    route: RouteDefinition,
) -> ConfigStoreResult<()> {
    validate_route_entity(&route)
        .map_err(|error| StoreError::Validation(error.message().to_string()))?;
    let route_name = route.id.clone();
    vec_store(store, |c| &mut c.routes, |r| &r.id)
        .create(route, "路由名称")
        .await?;
    log::info!("成功添加路由 [name={}]", route_name);
    Ok(())
}

/// 更新单条路由（保留既有 `plugins` 列表不被覆盖）。
async fn update_route_in_store(
    store: &Arc<dyn ConfigStore>,
    route_id: &str,
    mut route: RouteDefinition,
) -> ConfigStoreResult<()> {
    validate_route_entity(&route)
        .map_err(|error| StoreError::Validation(error.message().to_string()))?;
    let route_id_for_modify = route_id.to_string();
    store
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

/// 获取路由列表（直接复用 `galax_model::RouteDefinition` 契约）。
pub async fn get_routes(State(state): State<Arc<AppState>>) -> ApiResult<Vec<RouteDefinition>> {
    let config = state
        .load_config_cached()
        .await
        .map_err(|e| ApiError::internal("读取路由配置失败", e))?;
    ok_json(config.routes.clone())
}

/// 新建路由（严格 create 语义:拒绝重复）。
pub async fn create_route(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<RouteDefinition>,
) -> ApiCreated<()> {
    create_route_in_store(&state.config_store, payload).await?;
    created_json(())
}

/// 更新路由。
pub async fn update_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
    Json(payload): Json<RouteDefinition>,
) -> ApiResult<()> {
    if payload.id != route_id {
        return Err(ApiError::bad_request(format!(
            "路由名称不可修改:路径 [{}] 与请求体 id [{}] 不一致,改名请删除后重建",
            route_id, payload.id
        )));
    }
    update_route_in_store(&state.config_store, &route_id, payload).await?;
    ok_json(())
}

/// 删除路由。
pub async fn delete_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> ApiResult<()> {
    vec_store(&state.config_store, |c| &mut c.routes, |r| &r.id)
        .delete_strict(&route_id, "未找到要删除的路由")
        .await?;
    log::info!("成功删除路由 [id={}]", route_id);
    ok_json(())
}

/// 路由插件列表查询参数。
#[derive(Debug, Default, serde::Deserialize)]
pub struct RoutePluginsQuery {
    #[serde(default)]
    pub enabled_only: bool,
}

/// 获取指定路由的插件列表（默认返回全部内置插件 + 回显；`enabled_only=true` 时仅返回已启用插件）。
pub async fn get_route_plugins(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
    Query(query): Query<RoutePluginsQuery>,
) -> ApiResult<Vec<serde_json::Value>> {
    let config = state
        .load_config_cached()
        .await
        .map_err(|e| ApiError::internal("读取路由插件配置失败", e))?;
    let route = config
        .routes
        .iter()
        .find(|route| route.id == route_id)
        .ok_or_else(|| StoreError::NotFound(format!("未找到路由: {route_id}")))?;
    ok_json(build_plugin_view_list(
        &route.plugins,
        0,
        "custom",
        query.enabled_only,
    ))
}

/// 更新指定路由的某个插件配置（启用/禁用 + 参数落盘）。
pub async fn update_route_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath((route_id, plugin_name)): AxumPath<(String, String)>,
    Json(payload): Json<PluginConfigPayload>,
) -> ApiResult<()> {
    let args = parse_plugin_yaml_args(&payload.config_yaml).map_err(ApiError::bad_request)?;
    let plugin = payload.enabled.then_some(PluginDefinition {
        name: plugin_name.clone(),
        args,
        order: payload.priority.unwrap_or(0),
    });
    if let Some(def) = plugin.as_ref() {
        galax_plugin::factory::validate_plugin(def)
            .map_err(|error| StoreError::Validation(format!("插件配置无效: {error:#}")))?;
    }
    let route_id_for_modify = route_id.clone();
    let plugin_name_for_modify = plugin_name;
    state
        .config_store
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
    ok_json(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use galax_config::{ConfigStore, FileConfigStore};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use crate::application::load_config_snapshot;

    fn test_store() -> (TempDir, Arc<dyn ConfigStore>) {
        let directory = tempdir().expect("临时目录应创建成功");
        let path = directory.path().join("gateway-dynamic.yaml");
        fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let store = Arc::new(FileConfigStore::new(path).expect("测试配置仓库应创建成功"));
        (directory, store)
    }

    #[tokio::test]
    async fn route_crud_preserves_atomic_contract() {
        let (_directory, store) = test_store();
        let route = RouteDefinition::new("orders", "lb://order-service");

        create_route_in_store(&store, route.clone())
            .await
            .expect("创建路由应成功");
        assert_eq!(
            load_config_snapshot(&store)
                .await
                .expect("读取路由应成功")
                .routes
                .len(),
            1
        );
        assert!(matches!(
            create_route_in_store(&store, route).await,
            Err(StoreError::Conflict(_))
        ));

        let mut updated = RouteDefinition::new("orders", "lb://order-service-v2");
        updated.plugins.push(PluginDefinition {
            name: "RequestId".to_string(),
            args: None,
            order: 0,
        });
        update_route_in_store(&store, "orders", updated)
            .await
            .expect("更新路由应成功");
        let listed = &load_config_snapshot(&store)
            .await
            .expect("读取更新后路由应成功")
            .routes;
        assert_eq!(listed[0].uri, "lb://order-service-v2");
        assert!(listed[0].plugins.is_empty(), "更新接口不得覆盖插件列表");

        vec_store(&store, |c| &mut c.routes, |r| &r.id)
            .delete_strict("orders", "未找到要删除的路由")
            .await
            .expect("删除路由应成功");
        assert!(
            load_config_snapshot(&store)
                .await
                .expect("读取路由应成功")
                .routes
                .is_empty()
        );

        let invalid = RouteDefinition::new("bad-scheme", "ftp://127.0.0.1:21");
        assert!(matches!(
            create_route_in_store(&store, invalid).await,
            Err(StoreError::Validation(_))
        ));
    }
}
