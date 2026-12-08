use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::models::{
    FrontendRoute, RoutePluginPayload, frontend_to_route_def, route_def_to_frontend,
};
use crate::service::{ApiResponse, AppState};

// 获取路由列表
pub async fn get_routes(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    let frontend_routes: Vec<FrontendRoute> =
        config.routes.iter().map(route_def_to_frontend).collect();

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

    // 「检查存在 + 写入」在 modify_all 闭包内原子完成(后端全程持锁),
    // 杜绝旧「先 load 检查再 save」的 TOCTOU 竞态
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config.routes.iter().any(|r| r.id == route_def.id) {
                anyhow::bail!(StoreError::Conflict(format!(
                    "路由名称 [{}] 已存在",
                    route_def.id
                )));
            }
            config.routes.push(route_def);
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功添加路由 [name={}]", payload.name);
            // 资源创建语义:201 Created(与 create_user 一致),200 OK 会让
            // 前端无法区分创建成功与幂等更新成功。
            (StatusCode::CREATED, Json(ApiResponse::success(()))).into_response()
        }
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
    let mut route_def = match frontend_to_route_def(&payload) {
        Ok(def) => def,
        Err(err_msg) => {
            return bad_request(err_msg);
        }
    };

    // 前端路由表单不含插件:在 update_route_with 持锁闭包内部继承现有路由的最新插件配置，防止 TOCTOU 竞态覆盖
    let result = state
        .config_store
        .update_route_with(
            &route_id,
            Box::new(move |route| {
                route_def.plugins = route.plugins.clone();
                *route = route_def;
                Ok(())
            }),
        )
        .await;

    match result {
        Ok(true) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功更新路由 [id={}]", route_id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Ok(false) => not_found(format!("未找到要修改的路由: {}", route_id)),
        Err(e) => map_store_err(e),
    }
}

// 删除路由
pub async fn delete_route(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    // 「检查存在 + 删除」在闭包内原子完成;不存在时抛 NotFound 标记 -> 404
    let route_id_for_log = route_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let before = config.routes.len();
            config.routes.retain(|r| r.id != route_id);
            if config.routes.len() == before {
                anyhow::bail!(StoreError::NotFound(format!(
                    "未找到要删除的路由: {}",
                    route_id
                )));
            }
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功删除路由 [id={}]", route_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 获取指定路由的插件列表（返回所有内置可用插件 + 该路由已启用的回显）
pub async fn get_route_plugins(
    State(state): State<Arc<AppState>>,
    AxumPath(route_id): AxumPath<String>,
) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    // 查找路由的已有插件配置
    let existing_plugins = config
        .routes
        .iter()
        .find(|r| r.id == route_id)
        .map(|r| r.plugins.clone())
        .unwrap_or_default();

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
    let enabled = payload.enabled;
    let priority = payload.priority;

    // 保存前预检(仅启用时):配置无法构建(未知插件名/缺失必填字段等)当场 400,
    // 避免「保存成功但运行期构建失败静默跳过」的隐蔽失败。
    if enabled {
        let def = galax_router::PluginDefinition {
            name: plugin_name.clone(),
            args: args.clone(),
            order: priority,
        };
        if let Err(e) = galax_plugin::factory::validate_plugin(&def) {
            return bad_request(format!("插件配置无效: {e:#}"));
        }
    }

    // 嵌套修改走 update_route_with:闭包在后端保护域内执行(File 全程写锁),
    // 「读出路由 -> 改插件 -> 校验 -> 落盘」全程原子,
    // 不再像旧实现那样在锁外 load 再整条 save(与并发写之间存在丢失更新)
    let result = state
        .config_store
        .update_route_with(
            &route_id,
            Box::new(move |route| {
                // 先移除同名插件（无论启用还是禁用都重置）
                route.plugins.retain(|p| p.name != plugin_name);
                // 仅在启用时重新插入
                if enabled {
                    route.plugins.push(galax_router::PluginDefinition {
                        name: plugin_name,
                        args,
                        order: priority,
                    });
                }
                Ok(())
            }),
        )
        .await;

    match result {
        Ok(true) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功更新路由 [id={}] 的插件配置", route_id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Ok(false) => not_found(format!("未找到路由: {}", route_id)),
        Err(e) => map_store_err(e),
    }
}
