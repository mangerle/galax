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
    FrontendRoute, RoutePluginPayload, frontend_to_route_def, route_def_to_frontend,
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

    let mut response_plugins = Vec::new();
    // 已配置但不在内置清单中的插件(如 YAML 手写路由挂载的自定义/未知插件名):
    // 以 custom 条目返回,前端可见且可编辑——否则 UI 显示「未配置」,保存时
    // 因 update_route_plugin 按名替换而静默丢弃该插件(配置消失)。
    let mut covered: Vec<&str> = Vec::new();
    for p_meta in all_plugin_metas() {
        let route_plugin = existing_plugins.iter().find(|p| p.name == p_meta.name);
        let enabled = route_plugin.is_some();
        let priority = route_plugin.map(|p| p.order).unwrap_or(0);
        let config_yaml = route_plugin
            .and_then(|p| p.args.as_ref())
            .and_then(|args| serde_yaml::to_string(args).ok())
            .unwrap_or_default();
        if enabled {
            covered.push(p_meta.name);
        }

        response_plugins.push(serde_json::json!({
            "name": p_meta.name,
            "title": p_meta.title,
            "description": p_meta.description,
            "category": p_meta.category,
            "builtIn": true,
            "enabled": enabled,
            "priority": priority,
            "configYaml": config_yaml
        }));
    }
    // 兜底:内置清单外的已配置插件(与 get_global_plugins 的自定义条目处理一致)
    for p in existing_plugins
        .iter()
        .filter(|p| !covered.contains(&p.name.as_str()))
    {
        response_plugins.push(serde_json::json!({
            "name": p.name,
            "title": p.name,
            "description": "自定义插件(不在内置清单中)",
            "category": "custom",
            "builtIn": false,
            "enabled": true,
            "priority": p.order,
            "configYaml": p.args.as_ref()
                .and_then(|args| serde_yaml::to_string(args).ok())
                .unwrap_or_default()
        }));
    }

    (StatusCode::OK, Json(ApiResponse::success(response_plugins))).into_response()
}

/// 更新指定路由的某个插件配置（启用/禁用 + 参数落盘）
pub async fn update_route_plugin(
    State(state): State<Arc<AppState>>,
    AxumPath((route_id, plugin_name)): AxumPath<(String, String)>,
    Json(payload): Json<RoutePluginPayload>,
) -> impl IntoResponse {
    // 插件参数 YAML 先行解析(400 提前失败,不进入写路径)
    let args: Option<serde_json::Value> = if payload.config_yaml.trim().is_empty() {
        None
    } else {
        match serde_yaml::from_str::<serde_json::Value>(&payload.config_yaml) {
            Ok(v) => Some(v),
            Err(e) => {
                return bad_request(format!("插件配置 YAML 语法解析失败: {}", e));
            }
        }
    };
    let plugin = payload.enabled.then_some(galax_router::PluginDefinition {
        name: plugin_name.clone(),
        args,
        order: payload.priority,
    });
    let app = RouteApplication::new(state.config_store.clone());
    match app.update_plugin(&route_id, &plugin_name, plugin).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(e) => map_store_err(e),
    }
}
