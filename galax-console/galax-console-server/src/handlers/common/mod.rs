//! 控制台 handler 共享项:错误映射、错误响应生成器、内置插件元数据、审计辅助与运行态节点选择参数。
//!
//! 各资源 handler 子模块经 `use super::common::*` 引入这些共享项。配置读写与密码安全逻辑
//! 统一收敛至 `crate::application`，handler 只保留 HTTP 请求解析、错误映射与认证上下文。

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

use crate::admin::{AdminError, AuditLogStore, NewAuditLog};
use crate::service::ApiResponse;
pub(crate) use galax_config::store::StoreError;
use galax_console_contracts::{NodeSelector, PluginCatalog};

/// 控制台插件启停与 YAML 配置更新载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfigPayload {
    pub enabled: bool,
    pub config_yaml: String,
    pub priority: Option<i32>,
}

/// 统一映射配置仓库写入错误:业务冲突 -> 409,目标不存在 -> 404,
/// 语义校验失败 -> 400,操作超时 -> 504,其余(IO/后端故障等) -> 500。
pub(crate) fn map_store_err(store_err: StoreError) -> Response {
    match &store_err {
        StoreError::Conflict(msg) => error_response(StatusCode::CONFLICT, 409, msg.clone()),
        StoreError::NotFound(msg) => not_found(msg.clone()),
        StoreError::Validation(msg) => bad_request(msg.clone()),
        StoreError::Timeout { .. } => {
            log::error!("写入动态配置超时: {}", store_err);
            error_response(StatusCode::GATEWAY_TIMEOUT, 504, store_err.to_string())
        }
        StoreError::Backend(details) => {
            // 错误详情只进日志,不回显给客户端(可能包含 MySQL 驱动错误/文件路径等内部细节)
            log::error!("写入动态配置后端异常: {}", details);
            internal_server_error("保存动态配置失败")
        }
    }
}

/// 当前登录用户,由认证中间件解析后注入到请求扩展中供下游 handler 使用。
#[derive(Clone)]
pub struct CurrentUser {
    pub username: String,
    pub role: crate::models::UserRole,
}

/// 会话有效期:勾选"自动登录"为 7 天,否则为 1 小时。
pub(crate) fn session_ttl(remember: bool) -> Duration {
    if remember {
        Duration::from_secs(7 * 24 * 60 * 60)
    } else {
        Duration::from_secs(60 * 60)
    }
}

pub(crate) fn error_response(
    status: StatusCode,
    code: u16,
    message: impl Into<String>,
) -> Response {
    (
        status,
        Json(ApiResponse {
            code,
            data: (),
            message: message.into(),
        }),
    )
        .into_response()
}

pub(crate) fn bad_request(message: impl Into<String>) -> Response {
    error_response(StatusCode::BAD_REQUEST, 400, message)
}

pub(crate) fn unauthorized(message: impl Into<String>) -> Response {
    error_response(StatusCode::UNAUTHORIZED, 401, message)
}

pub(crate) fn not_found(message: impl Into<String>) -> Response {
    error_response(StatusCode::NOT_FOUND, 404, message)
}

pub(crate) fn internal_server_error(message: impl Into<String>) -> Response {
    error_response(StatusCode::INTERNAL_SERVER_ERROR, 500, message)
}

/// 控制台统一 HTTP 错误响应载体，配合 `ApiResult<T>` 消除各 handler 重复 `match` 样板。
pub(crate) struct ApiError(Response);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.0
    }
}

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        Self(map_store_err(err))
    }
}

/// 统一映射管理端存储错误：与配置仓库错误映射保持相同 HTTP 语义分类。
pub(crate) fn map_admin_err(admin_err: AdminError) -> Response {
    match &admin_err {
        AdminError::Conflict(msg) => error_response(StatusCode::CONFLICT, 409, msg.clone()),
        AdminError::NotFound(msg) => not_found(msg.clone()),
        AdminError::Validation(msg) => bad_request(msg.clone()),
        AdminError::Timeout { .. } => {
            log::error!("管理端存储操作超时: {}", admin_err);
            error_response(StatusCode::GATEWAY_TIMEOUT, 504, admin_err.to_string())
        }
        AdminError::Backend(details) => {
            log::error!("管理端存储后端异常: {}", details);
            internal_server_error("管理端存储操作失败")
        }
    }
}

impl From<AdminError> for ApiError {
    fn from(err: AdminError) -> Self {
        Self(map_admin_err(err))
    }
}

impl ApiError {
    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self(bad_request(message))
    }

    pub(crate) fn unauthorized(message: impl Into<String>) -> Self {
        Self(unauthorized(message))
    }

    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self(error_response(StatusCode::FORBIDDEN, 403, message))
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self(error_response(StatusCode::CONFLICT, 409, message))
    }

    pub(crate) fn too_many_requests(message: impl Into<String>) -> Self {
        Self(error_response(StatusCode::TOO_MANY_REQUESTS, 429, message))
    }

    pub(crate) fn internal(message: &'static str, error: impl std::fmt::Debug) -> Self {
        log::error!("{message}: {:?}", error);
        Self(internal_server_error(message))
    }
}

/// 控制台 JSON 接口统一返回类型。
pub(crate) type ApiResult<T> = Result<Json<ApiResponse<T>>, ApiError>;

/// 控制台资源创建接口统一返回类型（201 Created + 标准响应体）。
pub(crate) type ApiCreated<T> = Result<(StatusCode, Json<ApiResponse<T>>), ApiError>;

#[inline]
pub(crate) fn ok_json<T>(data: T) -> ApiResult<T> {
    Ok(Json(ApiResponse::success(data)))
}

#[inline]
pub(crate) fn created_json<T>(data: T) -> ApiCreated<T> {
    Ok((StatusCode::CREATED, Json(ApiResponse::success(data))))
}

/// 统一解析插件 YAML 配置文本为可选 `serde_json::Value`。
pub(crate) fn parse_plugin_yaml_args(yaml: &str) -> Result<Option<serde_json::Value>, String> {
    if yaml.trim().is_empty() {
        return Ok(None);
    }
    yaml_serde::from_str::<serde_json::Value>(yaml)
        .map(Some)
        .map_err(|e| format!("YAML 格式解析失败: {e}"))
}

/// 统一组装控制台插件视图列表（供全局插件与路由级插件列表接口共用）。
/// `enabled_only` 为 `true` 时仅返回已启用的插件，避免展开行等场景全量构造 30+ 个未启用插件元数据。
pub(crate) fn build_plugin_view_list(
    plugin_catalog: &dyn PluginCatalog,
    existing_plugins: &[galax_model::PluginDefinition],
    default_priority: i32,
    custom_category: &str,
    enabled_only: bool,
) -> Vec<serde_json::Value> {
    let metas = plugin_catalog.plugin_metas();
    let capacity = if enabled_only {
        existing_plugins.len()
    } else {
        metas.len() + existing_plugins.len()
    };
    let mut response_plugins = Vec::with_capacity(capacity);
    let mut covered: Vec<&str> = Vec::with_capacity(existing_plugins.len());

    for p_meta in metas.iter() {
        let configured = existing_plugins.iter().find(|p| p.name == p_meta.name);
        let enabled = configured.is_some();
        if enabled_only && !enabled {
            continue;
        }
        let priority = configured.map(|p| p.order).unwrap_or(default_priority);
        let config_yaml = configured
            .and_then(|p| p.args.as_ref())
            .and_then(|args| yaml_serde::to_string(args).ok())
            .unwrap_or_default();
        if enabled {
            covered.push(p_meta.name.as_str());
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

    for p in existing_plugins
        .iter()
        .filter(|p| !covered.contains(&p.name.as_str()))
    {
        let config_yaml = p
            .args
            .as_ref()
            .and_then(|args| yaml_serde::to_string(args).ok())
            .unwrap_or_default();
        response_plugins.push(serde_json::json!({
            "name": p.name,
            "title": format!("{} (自定义)", p.name),
            "description": format!("自定义插件(不在内置清单中)，优先级 order 为 {}。", p.order),
            "category": custom_category,
            "builtIn": false,
            "enabled": true,
            "priority": p.order,
            "configYaml": config_yaml
        }));
    }

    response_plugins
}

/// best-effort 写入管理端审计日志：失败只记录告警，不影响主业务响应。
pub(crate) async fn record_audit_best_effort(store: &Arc<dyn AuditLogStore>, entry: NewAuditLog) {
    if let Err(error) = store.record_audit(entry).await {
        log::warn!("写入管理端审计日志失败: {error}");
    }
}

/// 将受保护写请求映射为审计动作分类（不记录请求体，避免敏感信息落库）。
pub(crate) fn audit_action_for_mutation(method: &str, path: &str) -> String {
    let category = if path.starts_with("/users") {
        "user_management"
    } else if path.starts_with("/user/") {
        "user_self_service"
    } else if path.starts_with("/session") {
        "session"
    } else {
        "config_change"
    };
    format!("{category}:{method}")
}

/// 运行态查询节点选择参数（`node_id` 缺省为最近在线节点，`cluster` 为集群聚合）。
#[derive(Debug, Default, serde::Deserialize)]
pub struct NodeSelectionQuery {
    pub node_id: Option<String>,
}

impl NodeSelectionQuery {
    pub(crate) fn selector(&self) -> NodeSelector {
        NodeSelector::parse(self.node_id.as_deref())
    }
}
