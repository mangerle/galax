use super::common::*;
use axum::{
    Json,
    extract::{Path as AxumPath, State},
    http::StatusCode,
    response::IntoResponse,
};
use std::sync::Arc;

use crate::service::{ApiResponse, AppState};

/// 获取 MCP 服务列表及其运行期 Tool 数量和健康状况
pub async fn get_mcp_services(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let config = load_config_or_err!(state);

    #[derive(serde::Serialize)]
    struct McpServiceFrontendItem {
        id: String,
        enabled: bool,
        description: Option<String>,
        base_path: Option<String>,
        openapi: galax_config::OpenapiConfig,
        upstream: Option<String>,
        tool_count: usize,
        healthy: bool,
        error_msg: Option<String>,
    }

    let gw_state = state.gateway.state.load();
    let runtime_services = gw_state.mcp_registry.services_map();

    let items: Vec<McpServiceFrontendItem> = config
        .mcp_services
        .iter()
        .map(|svc| {
            let (tool_count, healthy, error_msg) = if let Some(rt) = runtime_services.get(&svc.id) {
                (rt.tools_count(), rt.enabled, None)
            } else {
                (0, false, Some("未就绪或解析规范文件失败".to_string()))
            };

            McpServiceFrontendItem {
                id: svc.id.clone(),
                enabled: svc.enabled,
                description: svc.description.clone(),
                base_path: svc.base_path.clone(),
                openapi: svc.openapi.clone(),
                upstream: svc.upstream.clone(),
                tool_count,
                healthy,
                error_msg,
            }
        })
        .collect();

    (StatusCode::OK, Json(ApiResponse::success(items))).into_response()
}

/// 新建 MCP 服务配置(严格 create 语义:拒绝重复与保留字)
pub async fn create_mcp_service(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<galax_config::McpServiceConfig>,
) -> impl IntoResponse {
    let svc_id = payload.id.clone();

    // 「存在性/保留字检查 + 写入」在 modify_all 闭包内原子完成
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            if config.mcp_services.iter().any(|s| s.id == payload.id) {
                anyhow::bail!(ConflictErr(format!("MCP 服务 ID [{}] 已存在", payload.id)));
            }
            if payload.id == "sse" || payload.id == "messages" {
                anyhow::bail!(ConflictErr(
                    "MCP 服务 ID 不能为保留字 'sse' 或 'messages'".to_string()
                ));
            }
            config.mcp_services.push(payload);
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功添加 MCP 服务 [id={}]", svc_id);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 更新已有 MCP 服务配置
pub async fn update_mcp_service(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
    Json(payload): Json<galax_config::McpServiceConfig>,
) -> impl IntoResponse {
    // 「定位目标 + 新 id 冲突/保留字检查 + 替换」在闭包内原子完成(允许通过 payload.id 改名)
    let service_id_for_log = service_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let idx = match config.mcp_services.iter().position(|s| s.id == service_id) {
                Some(i) => i,
                None => {
                    anyhow::bail!(NotFoundErr(format!(
                        "未找到要修改的 MCP 服务: {}",
                        service_id
                    )));
                }
            };
            if payload.id != service_id && config.mcp_services.iter().any(|s| s.id == payload.id) {
                anyhow::bail!(ConflictErr(format!(
                    "新的 MCP 服务 ID [{}] 已存在",
                    payload.id
                )));
            }
            if payload.id == "sse" || payload.id == "messages" {
                anyhow::bail!(ConflictErr(
                    "MCP 服务 ID 不能为保留字 'sse' 或 'messages'".to_string()
                ));
            }
            config.mcp_services[idx] = payload;
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功更新 MCP 服务 [id={}]", service_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 删除 MCP 服务配置
pub async fn delete_mcp_service(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
) -> impl IntoResponse {
    // 「检查存在 + 删除」在闭包内原子完成;不存在时抛 NotFound 标记 -> 404
    let service_id_for_log = service_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let before = config.mcp_services.len();
            config.mcp_services.retain(|s| s.id != service_id);
            if config.mcp_services.len() == before {
                anyhow::bail!(NotFoundErr(format!(
                    "未找到要删除的 MCP 服务: {}",
                    service_id
                )));
            }
            Ok(())
        }))
        .await;

    match result {
        Ok(()) => {
            // 配置快照缓存失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            log::info!("成功删除 MCP 服务 [id={}]", service_id_for_log);
            (StatusCode::OK, Json(ApiResponse::success(()))).into_response()
        }
        Err(e) => map_store_err(e),
    }
}

/// 获取特定 MCP 服务运行时已成功解析加载的工具明细
pub async fn get_mcp_service_tools(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
) -> impl IntoResponse {
    let gw_state = state.gateway.state.load();
    let runtime_services = gw_state.mcp_registry.services_map();

    let tools = match runtime_services.get(&service_id) {
        Some(rt) => {
            #[derive(serde::Serialize)]
            struct ToolFrontendItem {
                name: String,
                description: String,
                input_schema: serde_json::Value,
            }

            let items: Vec<ToolFrontendItem> = rt
                .meta_map()
                .values()
                .map(|tool| ToolFrontendItem {
                    name: tool.tool_name.clone(),
                    description: tool.description.clone(),
                    input_schema: serde_json::to_value(&tool.input_schema).unwrap_or_default(),
                })
                .collect();
            items
        }
        None => vec![],
    };

    (StatusCode::OK, Json(ApiResponse::success(tools))).into_response()
}
