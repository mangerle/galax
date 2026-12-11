use super::common::*;
use axum::{
    Json,
    extract::{Extension, Path as AxumPath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

use crate::application::McpApplication;
use crate::service::{ApiResponse, AppState};

/// Local OpenAPI 源等价于服务器任意文件读取，仅允许管理员配置。
fn reject_local_source_for_user(
    current: &CurrentUser,
    source: &galax_config::OpenapiLocation,
) -> Option<Response> {
    if current.role == galax_model::UserRole::Admin {
        return None;
    }
    if matches!(source, galax_config::OpenapiLocation::Local { .. }) {
        return Some(error_response(
            StatusCode::FORBIDDEN,
            403,
            "OpenAPI 本地文件源仅管理员可配置(可读取服务器本地文件)",
        ));
    }
    None
}

/// 获取 MCP 服务列表及其运行期 Tool 数量和健康状况。
pub async fn get_mcp_services(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let app = McpApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.list().await {
        Ok(items) => (StatusCode::OK, Json(ApiResponse::success(items))).into_response(),
        Err(error) => {
            log::error!("读取 MCP 服务配置失败: {:?}", error);
            internal_server_error("读取 MCP 服务配置失败")
        }
    }
}

/// 新建 MCP 服务配置，拒绝重复与保留字。
pub async fn create_mcp_service(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(payload): Json<galax_config::McpServiceConfig>,
) -> impl IntoResponse {
    if let Some(response) = reject_local_source_for_user(&current, &payload.openapi.source) {
        return response;
    }
    let app = McpApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.create(payload).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 更新已有 MCP 服务配置。
pub async fn update_mcp_service(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    AxumPath(service_id): AxumPath<String>,
    Json(payload): Json<galax_config::McpServiceConfig>,
) -> impl IntoResponse {
    if let Some(response) = reject_local_source_for_user(&current, &payload.openapi.source) {
        return response;
    }
    let app = McpApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.update(&service_id, payload).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 删除 MCP 服务配置。
pub async fn delete_mcp_service(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
) -> impl IntoResponse {
    let app = McpApplication::new(state.runtime.clone(), state.config_store.clone());
    match app.delete(&service_id).await {
        Ok(()) => (StatusCode::OK, Json(ApiResponse::success(()))).into_response(),
        Err(error) => map_store_err(error),
    }
}

/// 获取特定 MCP 服务运行时已成功解析加载的工具明细。
pub async fn get_mcp_service_tools(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
) -> impl IntoResponse {
    let app = McpApplication::new(state.runtime.clone(), state.config_store.clone());
    let tools = app.tools(&service_id);
    (StatusCode::OK, Json(ApiResponse::success(tools))).into_response()
}
