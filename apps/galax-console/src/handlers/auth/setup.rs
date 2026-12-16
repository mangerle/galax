//! 控制台首次初始化接口（查询初始化状态与创建首个管理员）。

use std::sync::Arc;

use axum::{Json, extract::State};

use super::super::common::*;
use super::{
    IssueLoginParams, issue_login_response, record_auth_audit, resolve_gateway_listen_info,
};
use crate::models::{INITIAL_TOKEN_VERSION, LoginResponse, SetupRequest, UserRole};
use crate::service::AppState;

/// 查询控制台初始化状态。前端据此判断显示引导页或登录页。
pub async fn setup_status_handler(
    State(state): State<Arc<AppState>>,
) -> ApiResult<serde_json::Value> {
    let initialized = state
        .user_store
        .setup_initialized()
        .await
        .map_err(|error| ApiError::internal("读取控制台初始化状态失败", error))?;
    ok_json(serde_json::json!({ "initialized": initialized }))
}

/// 首次初始化:设置首个管理员密码。仅管理端用户表为空时可调，否则 409。
pub async fn setup_init_handler(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<SetupRequest>,
) -> ApiResult<LoginResponse> {
    let app = state.user_app();
    let initialized = state
        .user_store
        .setup_initialized()
        .await
        .map_err(|error| ApiError::internal("读取控制台初始化状态失败", error))?;
    if initialized {
        return Err(ApiError::conflict("控制台已初始化,请使用登录接口"));
    }
    // 并发闸:限制本实例 setup/init 并发，缓解未初始化期间 argon2 哈希的 CPU DoS；
    // 跨实例幂等由管理端数据库事务内的初始化锁行保证。
    let _permit = state
        .setup_semaphore
        .acquire()
        .await
        .map_err(|e| ApiError::internal("初始化服务暂不可用", e))?;
    app.initialize_admin(payload.username.clone(), payload.password)
        .await?;
    record_auth_audit(
        &state,
        &payload.username,
        "setup_init",
        "/api/setup/init",
        200,
        "初始化首个管理员",
    )
    .await;
    let (proto, port) = resolve_gateway_listen_info(&state).await;
    issue_login_response(IssueLoginParams {
        username: &payload.username,
        role: UserRole::Admin,
        token_version: INITIAL_TOKEN_VERSION,
        remember: false,
        encoding_key: &state.jwt_encoding_key,
        gateway_protocol: &proto,
        gateway_port: port,
    })
}
