use super::common::*;
use axum::{
    Json,
    extract::{Extension, Path as AxumPath, State},
};
use std::sync::Arc;

use crate::application::McpServiceSummary;
use crate::service::AppState;

/// Local OpenAPI 源等价于服务器任意文件读取，仅允许管理员配置。
fn ensure_local_source_allowed(
    current: &CurrentUser,
    source: &galax_model::OpenapiLocation,
) -> Result<(), ApiError> {
    if current.role != galax_model::UserRole::Admin
        && matches!(source, galax_model::OpenapiLocation::Local { .. })
    {
        return Err(ApiError::forbidden(
            "OpenAPI 本地文件源仅管理员可配置(可读取服务器本地文件)",
        ));
    }
    Ok(())
}

/// 获取 MCP 服务列表及其运行期 Tool 数量和健康状况。
pub async fn get_mcp_services(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Vec<McpServiceSummary>> {
    let services = state
        .mcp_app()
        .list()
        .await
        .map_err(|e| ApiError::internal("读取 MCP 服务配置失败", e))?;
    ok_json(services)
}

/// 新建 MCP 服务配置（201 Created），拒绝重复与保留字。
pub async fn create_mcp_service(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    Json(payload): Json<galax_model::McpServiceConfig>,
) -> ApiCreated<()> {
    ensure_local_source_allowed(&current, &payload.openapi.source)?;
    state.mcp_app().create(payload).await?;
    created_json(())
}

/// 更新已有 MCP 服务配置。
pub async fn update_mcp_service(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    AxumPath(service_id): AxumPath<String>,
    Json(payload): Json<galax_model::McpServiceConfig>,
) -> ApiResult<()> {
    ensure_local_source_allowed(&current, &payload.openapi.source)?;
    state.mcp_app().update(&service_id, payload).await?;
    ok_json(())
}

/// 删除 MCP 服务配置。
pub async fn delete_mcp_service(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
) -> ApiResult<()> {
    state.mcp_app().delete(&service_id).await?;
    ok_json(())
}

/// 获取特定 MCP 服务运行时已成功解析加载的工具明细（零拷贝直出预序列化 JSON 切片）。
pub async fn get_mcp_service_tools(
    State(state): State<Arc<AppState>>,
    AxumPath(service_id): AxumPath<String>,
) -> ApiResult<Arc<[Box<serde_json::value::RawValue>]>> {
    ok_json(state.mcp_app().tools(&service_id))
}
