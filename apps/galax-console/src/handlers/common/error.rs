//! 控制台 HTTP 错误映射与统一 JSON 响应构造器。

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};

use crate::admin::AdminError;
use crate::server::ApiResponse;
pub(crate) use galax_config::store::StoreError;

/// 统一映射配置仓库写入错误: 业务冲突 -> 409, 目标不存在 -> 404,
/// 语义校验失败 -> 400, 操作超时 -> 504, 其余(IO/后端故障等) -> 500。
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

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self(not_found(message))
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self(error_response(StatusCode::CONFLICT, 409, message))
    }

    pub(crate) fn too_many_requests(message: impl Into<String>) -> Self {
        Self(error_response(StatusCode::TOO_MANY_REQUESTS, 429, message))
    }

    pub(crate) fn service_unavailable(message: impl Into<String>) -> Self {
        Self(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            503,
            message,
        ))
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
