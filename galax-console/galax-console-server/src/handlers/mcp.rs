use super::common::*;
use axum::{
    Json,
    extract::{Extension, Path as AxumPath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::sync::Arc;

use crate::service::{ApiResponse, AppState};

/// Local OpenAPI 源等价于「服务器任意文件读取」:网关重建时对该路径
/// `read_to_string` + 解析(JSON/YAML),解析产物(路径/描述)经
/// `/mcp/services/:id/tools` 暴露——user 角色可借此读取并外泄服务器上任意
/// 可解析的 JSON/YAML 文件,并构成文件存在性/可解析性 oracle。
/// 因此 Local 源仅限 admin 角色配置;user 角色只能使用 Remote(SSRF 已防护)
/// 与 Inline 源。返回 Some(403 响应)时调用方应直接返回。
fn reject_local_source_for_user(
    current: &CurrentUser,
    source: &galax_config::OpenapiLocation,
) -> Option<Response> {
    if current.role == galax_common::UserRole::Admin {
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
            // 注册表只收录 enabled 服务(build_mcp_registry 跳过禁用项):
            // 运行时缺失对「已禁用」是正常状态而非解析失败,状态文案必须区分,
            // 否则禁用服务误报「未就绪或解析规范文件失败」误导排障。
            let (tool_count, healthy, error_msg) = if let Some(rt) = runtime_services.get(&svc.id) {
                (rt.tools_count(), rt.enabled, None)
            } else if !svc.enabled {
                (0, false, Some("服务已禁用".to_string()))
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
    Extension(current): Extension<CurrentUser>,
    Json(payload): Json<galax_config::McpServiceConfig>,
) -> impl IntoResponse {
    let svc_id = payload.id.clone();

    // 越权拦截:Local OpenAPI 源 = 服务器任意文件读取,仅 admin 可配
    if let Some(resp) = reject_local_source_for_user(&current, &payload.openapi.source) {
        return resp;
    }

    // 语义校验预检:modify_all 内全量 validate 的错误统一映射 500,前端拿不到
    // 具体原因;此处按实体级规则预检(id 字符集/OpenAPI 来源/保留字等),
    // 失败直接回 400 携带具体原因。锁内闭包仍按同规则复核(以锁内快照的
    // path_prefix 为准),预检只是快速失败路径,正确性由锁内校验兜底。
    let default_prefix = load_config_or_err!(state).mcp.path_prefix.clone();
    if let Err(e) = galax_common::validate_mcp_entity(&payload, &default_prefix) {
        return bad_request(e.to_string());
    }

    // 「存在性检查 + 写入」在 modify_all 闭包内原子完成
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            // 语义校验以锁内快照的 path_prefix 为准,消除预检与写入之间
            // path_prefix 热更新导致的校验漂移;失败包装为 ValidationErr -> 400。
            // 保留字(sse/messages)与 id 字符集等规则已含在 validate_mcp_entity 中。
            galax_common::validate_mcp_entity(&payload, &config.mcp.path_prefix)
                .map_err(|e| StoreError::Validation(e.to_string()))?;
            if config.mcp_services.iter().any(|s| s.id == payload.id) {
                anyhow::bail!(StoreError::Conflict(format!(
                    "MCP 服务 ID [{}] 已存在",
                    payload.id
                )));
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
    Extension(current): Extension<CurrentUser>,
    AxumPath(service_id): AxumPath<String>,
    Json(payload): Json<galax_config::McpServiceConfig>,
) -> impl IntoResponse {
    // 越权拦截:Local OpenAPI 源 = 服务器任意文件读取,仅 admin 可配
    if let Some(resp) = reject_local_source_for_user(&current, &payload.openapi.source) {
        return resp;
    }

    // 语义校验预检(同 create):失败直接回 400 携带具体原因,
    // 避免落入 modify_all 全量 validate 的 500 笼统响应
    let default_prefix = load_config_or_err!(state).mcp.path_prefix.clone();
    if let Err(e) = galax_common::validate_mcp_entity(&payload, &default_prefix) {
        return bad_request(e.to_string());
    }

    // 「定位目标 + 新 id 冲突检查 + 替换」在闭包内原子完成(允许通过 payload.id 改名)
    let service_id_for_log = service_id.clone();
    let result = state
        .config_store
        .modify_all(Box::new(move |config| {
            let idx = match config.mcp_services.iter().position(|s| s.id == service_id) {
                Some(i) => i,
                None => {
                    anyhow::bail!(StoreError::NotFound(format!(
                        "未找到要修改的 MCP 服务: {}",
                        service_id
                    )));
                }
            };
            if payload.id != service_id && config.mcp_services.iter().any(|s| s.id == payload.id) {
                anyhow::bail!(StoreError::Conflict(format!(
                    "新的 MCP 服务 ID [{}] 已存在",
                    payload.id
                )));
            }
            // 语义校验以锁内快照的 path_prefix 为准(同 create);
            // 保留字(sse/messages)与 id 字符集等规则已含在 validate_mcp_entity 中。
            galax_common::validate_mcp_entity(&payload, &config.mcp.path_prefix)
                .map_err(|e| StoreError::Validation(e.to_string()))?;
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
                anyhow::bail!(StoreError::NotFound(format!(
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
