use super::common::*;
use axum::extract::{Extension, Path as AxumPath, Query, State};
use galax_model::{PluginDefinition, RouteDefinition};
use std::sync::Arc;

use crate::server::AppState;

/// 获取路由列表（直接复用 `galax_model::RouteDefinition` 契约）。
pub async fn get_routes(State(state): State<Arc<AppState>>) -> ApiResult<Vec<RouteDefinition>> {
    let routes = state
        .route_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取路由配置失败", e))?;
    ok_json(routes)
}

/// 新建路由（严格 create 语义:拒绝重复）。
pub async fn create_route(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    ApiJson(payload): ApiJson<RouteDefinition>,
) -> ApiCreated<()> {
    ensure_route_plugins_allowed(&current, &payload.plugins)?;
    state.route_app().create(payload).await?;
    created_json(())
}

/// 更新路由。
pub async fn update_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
    ApiJson(payload): ApiJson<RouteDefinition>,
) -> ApiResult<()> {
    if payload.id != route_id {
        return Err(ApiError::bad_request(format!(
            "路由名称不可修改:路径 [{}] 与请求体 id [{}] 不一致,改名请删除后重建",
            route_id, payload.id
        )));
    }
    state.route_app().update(&route_id, payload).await?;
    ok_json(())
}

/// 删除路由。
pub async fn delete_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> ApiResult<()> {
    state.route_app().delete(&route_id).await?;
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
    let route = state.route_app().get(&route_id).await?;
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
    Extension(current): Extension<CurrentUser>,
    AxumPath((route_id, plugin_name)): AxumPath<(String, String)>,
    ApiJson(payload): ApiJson<PluginConfigPayload>,
) -> ApiResult<()> {
    ensure_plugin_mutation_allowed(&current, &plugin_name)?;
    let plugin = if payload.enabled {
        let args = parse_plugin_yaml_args(&payload.config_yaml).map_err(ApiError::bad_request)?;
        Some(PluginDefinition {
            name: plugin_name.clone(),
            args,
            order: payload.priority.unwrap_or(0),
        })
    } else {
        None
    };
    state
        .route_app()
        .update_plugin(&route_id, &plugin_name, plugin)
        .await?;
    ok_json(())
}
