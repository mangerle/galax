use super::common::*;
use axum::extract::{Extension, Path as AxumPath, Query, State};
use std::sync::Arc;

use crate::server::AppState;
use galax_common::McpServiceSummary;

/// Local OpenAPI 源等价于服务器任意文件读取，仅允许管理员配置。
fn ensure_local_source_allowed(
    current: &CurrentUser,
    source: &galax_model::OpenapiLocation,
) -> Result<(), ApiError> {
    if current.role != crate::models::UserRole::Admin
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
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<Vec<McpServiceSummary>> {
    let services = state
        .mcp_app()
        .list(&query.selector())
        .await
        .map_err(|e| ApiError::internal("读取 MCP 服务配置失败", e))?;
    ok_json(services)
}

/// 新建 MCP 服务配置（201 Created），拒绝重复与保留字。
pub async fn create_mcp_service(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
    ApiJson(payload): ApiJson<galax_model::McpServiceConfig>,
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
    ApiJson(payload): ApiJson<galax_model::McpServiceConfig>,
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
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<serde_json::Value> {
    let tools = state
        .mcp_app()
        .tools(&query.selector(), &service_id)
        .await
        .map_err(|error| map_runtime_error("读取 MCP 工具明细失败", error))?;
    ok_json(tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use galax_model::OpenapiLocation;

    fn current_user(role: crate::models::UserRole) -> CurrentUser {
        CurrentUser {
            username: "tester".to_string(),
            role,
        }
    }

    #[test]
    fn local_openapi_source_is_admin_only() {
        let local = OpenapiLocation::Local {
            path: "/etc/passwd".to_string(),
        };
        let remote = OpenapiLocation::Remote {
            url: "https://example.com/openapi.json".to_string(),
            refresh_interval: 0,
        };
        let forbidden =
            ensure_local_source_allowed(&current_user(crate::models::UserRole::User), &local)
                .expect_err("普通用户配置本地文件源必须被拒绝");
        assert_eq!(forbidden.into_response().status(), 403);

        assert!(
            ensure_local_source_allowed(&current_user(crate::models::UserRole::User), &remote)
                .is_ok()
        );
        assert!(
            ensure_local_source_allowed(&current_user(crate::models::UserRole::Admin), &local)
                .is_ok()
        );
    }
}
