//! 控制台 handler 共享项:错误映射、错误响应生成器、内置插件元数据、密码校验、登录限流与会话辅助。
//!
//! 各资源 handler 子模块经 `use super::common::*` 引入这些共享项;
//! `load_config_or_err!` 宏定义在 [`crate::handlers`] 根,展开处依赖此处的
//! `internal_server_error`,故使用该宏的子模块需 `use super::common::*`。

mod password;
mod plugins;
mod rate_limit;

pub(crate) use password::{
    dummy_argon2_verify, hash_password, validate_password_strength, validate_username_format,
    verify_password,
};
pub(crate) use plugins::BUILT_IN_PLUGINS;
pub(crate) use rate_limit::LoginRateLimiter;

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::time::{Duration, SystemTime};

use crate::service::ApiResponse;
pub(crate) use galax_common::store::StoreError;

/// 统一映射配置仓库写入错误:业务冲突 -> 409,目标不存在 -> 404,
/// 语义校验失败 -> 400,操作超时 -> 504,其余(IO/后端故障等) -> 500。
pub(crate) fn map_store_err(e: anyhow::Error) -> Response {
    if let Some(store_err) = e.downcast_ref::<StoreError>() {
        return match store_err {
            StoreError::Conflict(msg) => error_response(StatusCode::CONFLICT, 409, msg.clone()),
            StoreError::NotFound(msg) => not_found(msg.clone()),
            StoreError::Validation(msg) => bad_request(msg.clone()),
            StoreError::Timeout { .. } => {
                log::error!("写入动态配置超时: {:?}", e);
                error_response(StatusCode::GATEWAY_TIMEOUT, 504, store_err.to_string())
            }
            StoreError::Backend(_) => {
                log::error!("写入动态配置后端异常: {:?}", e);
                internal_server_error("保存动态配置失败")
            }
        };
    }
    // 错误详情只进日志,不回显给客户端(可能包含 MySQL 驱动错误/文件路径等内部细节)
    log::error!("写入动态配置失败: {:?}", e);
    internal_server_error("保存动态配置失败")
}

/// 当前登录用户,由认证中间件解析后注入到请求扩展中供下游 handler 使用。
#[derive(Clone)]
pub struct CurrentUser {
    pub username: String,
    pub role: galax_common::UserRole,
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

/// 当前 Unix 秒时间戳。
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
