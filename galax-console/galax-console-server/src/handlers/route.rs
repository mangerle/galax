use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::application::RouteApplication;
use crate::models::{
    FrontendRoute, PluginConfigPayload, frontend_to_route_def, route_def_to_frontend,
};
use crate::service::{ApiResponse, AppState};

// 获取路由列表
pub async fn get_routes(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let app = RouteApplication::new(state.config_store.clone());
    let routes = match app.list().await {
        Ok(routes) => routes,
        Err(error) => {
            log::error!("读取路由配置失败: {:?}", error);
            return internal_server_error("读取路由配置失败");
        }
    };
    let frontend_routes: Vec<FrontendRoute> = routes.iter().map(route_def_to_frontend).collect();

    (StatusCode::OK, Json(ApiResponse::success(frontend_routes))).into_response()
}

// 新建路由(严格 create 语义:拒绝重复)
pub async fn create_route(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<FrontendRoute>,
) -> impl IntoResponse {
    let route_def = match frontend_to_route_def(&payload) {
        Ok(def) => def,
        Err(err_msg) => {
            return bad_request(err_msg);
        }
    };

    let app = RouteApplication::new(state.config_store.clone());
    match app.create(route_def).await {
        Ok(()) => (StatusCode::CREATED, Json(ApiResponse::success(()))).into_response(),
        Err(e) => map_store_err(e),
    }
}

// 更新路由
pub async fn update_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
    Json(payload): Json<FrontendRoute>,
) -> impl IntoResponse {
    // 路由名称(id)不可修改:frontend_to_route_def 用 name 作 id,若允许改名,
    // 后端 upsert 会按新 id 插入新行(重命名变复制),或覆盖另一条同名路由。
    // 与用户管理的「username 不可变」语义对齐,改名请删除后重建。
    if payload.name != route_id {
        return bad_request(format!(
            "路由名称不可修改:路径 [{}] 与请求体 name [{}] 不一致,改名请删除后重建",
            route_id, payload.name
        ));
    }
    let route_def = match frontend_to_route_def(&payload) {
        Ok(def) => def,
        Err(err_msg) => {
            return bad_request(err_msg);
        }
    };

    let app = RouteApplication::new(state.config_store.clone());
    match app.update(&route_id, route_def).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(e) => map_store_err(e),
    }
}

// 删除路由
pub async fn delete_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    let app = RouteApplication::new(state.config_store.clone());
    match app.delete(&route_id).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(e) => map_store_err(e),
    }
}

/// 获取指定路由的插件列表（返回所有内置可用插件 + 该路由已启用的回显）
pub async fn get_route_plugins(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    let app = RouteApplication::new(state.config_store.clone());
    let existing_plugins = match app.plugins(&route_id).await {
        Ok(plugins) => plugins,
        Err(StoreError::NotFound(_)) => Vec::new(),
        Err(error) => return map_store_err(error),
    };

    let response_plugins = build_plugin_view_list(&existing_plugins, 0, "custom");
    (StatusCode::OK, Json(ApiResponse::success(response_plugins))).into_response()
}

/// 更新指定路由的某个插件配置（启用/禁用 + 参数落盘）
pub async fn update_route_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath((route_id, plugin_name)): AxumPath<(String, String)>,
    Json(payload): Json<PluginConfigPayload>,
) -> impl IntoResponse {
    // 插件参数 YAML 先行解析(400 提前失败,不进入写路径)
    let args = match parse_plugin_yaml_args(&payload.config_yaml) {
        Ok(v) => v,
        Err(msg) => return bad_request(msg),
    };
    let plugin = payload.enabled.then_some(galax_model::PluginDefinition {
        name: plugin_name.clone(),
        args,
        order: payload.priority.unwrap_or(0),
    });
    let app = RouteApplication::new(state.config_store.clone());
    match app.update_plugin(&route_id, &plugin_name, plugin).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(e) => map_store_err(e),
    }
}
