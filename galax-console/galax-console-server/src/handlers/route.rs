use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::{
    FrontendRoute, PluginConfigPayload, frontend_to_route_def, route_def_to_frontend,
};
use crate::service::{ApiResponse, AppState};

/// 获取路由列表
pub async fn get_routes(State(state): State<Arc<AppState>>) -> ApiResult<Vec<FrontendRoute>> {
    let routes = state
        .route_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取路由配置失败", e))?;
    ok_json(routes.iter().map(route_def_to_frontend).collect())
}

/// 新建路由(严格 create 语义:拒绝重复)
pub async fn create_route(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<FrontendRoute>,
) -> Result<(StatusCode, Json<ApiResponse<()>>), ApiError> {
    let route_def = frontend_to_route_def(&payload).map_err(ApiError::bad_request)?;
    state.route_app().create(route_def).await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::success(()))))
}

/// 更新路由
pub async fn update_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
    Json(payload): Json<FrontendRoute>,
) -> ApiResult<()> {
    if payload.name != route_id {
        return Err(ApiError::bad_request(format!(
            "路由名称不可修改:路径 [{}] 与请求体 name [{}] 不一致,改名请删除后重建",
            route_id, payload.name
        )));
    }
    let route_def = frontend_to_route_def(&payload).map_err(ApiError::bad_request)?;
    state.route_app().update(&route_id, route_def).await?;
    ok_json(())
}

/// 删除路由
pub async fn delete_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> ApiResult<()> {
    state.route_app().delete(&route_id).await?;
    ok_json(())
}

/// 获取指定路由的插件列表（返回所有内置可用插件 + 该路由已启用的回显）
pub async fn get_route_plugins(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    let existing_plugins = match state.route_app().plugins(&route_id).await {
        Ok(plugins) => plugins,
        Err(StoreError::NotFound(_)) => Vec::new(),
        Err(error) => return Err(ApiError::from(error)),
    };
    ok_json(build_plugin_view_list(&existing_plugins, 0, "custom"))
}

/// 更新指定路由的某个插件配置（启用/禁用 + 参数落盘）
pub async fn update_route_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath((route_id, plugin_name)): AxumPath<(String, String)>,
    Json(payload): Json<PluginConfigPayload>,
) -> ApiResult<()> {
    let args = parse_plugin_yaml_args(&payload.config_yaml).map_err(ApiError::bad_request)?;
    let plugin = payload.enabled.then_some(galax_model::PluginDefinition {
        name: plugin_name.clone(),
        args,
        order: payload.priority.unwrap_or(0),
    });
    state
        .route_app()
        .update_plugin(&route_id, &plugin_name, plugin)
        .await?;
    ok_json(())
}
