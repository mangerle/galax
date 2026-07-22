use super::common::*;
use axum::{
    Extension, Json,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use std::sync::Arc;
use std::time::SystemTime;
use uuid::Uuid;

use crate::models::{LoginRequest, LoginResponse, UserInfo};
use crate::service::{ApiResponse, AppState, Session};

/// 认证中间件:校验 Authorization: Bearer <token>,通过后注入 [`CurrentUser`]。
pub async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string());

    let token = match token {
        Some(t) => t,
        None => return unauthorized("未登录或缺少认证信息"),
    };

    // 读锁校验会话有效性,避免长期持锁。
    let current = {
        let sessions = state.sessions.read().await;
        match sessions.get(&token) {
            Some(session) if !session.is_expired() => Some(CurrentUser {
                username: session.username.clone(),
                token: token.clone(),
            }),
            _ => None,
        }
    };

    match current {
        Some(current) => {
            let mut request = request;
            request.extensions_mut().insert(current);
            next.run(request).await
        }
        None => {
            // 过期或无效,清理可能存在的过期 token 后拒绝。
            state.sessions.write().await.remove(&token);
            unauthorized("登录已过期或凭证无效,请重新登录")
        }
    }
}

// ==================== API 路由处理器 ====================

/// 登录:校验账号密码,签发会话 token。
pub async fn login_handler(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<LoginRequest>,
) -> Response {
    let account = state
        .accounts
        .iter()
        .find(|a| a.username == payload.username && a.password == payload.password);

    match account {
        Some(acc) => {
            let token = Uuid::new_v4().to_string();
            let expires_at = SystemTime::now() + session_ttl(payload.remember);
            state.sessions.write().await.insert(
                token.clone(),
                Session {
                    username: acc.username.clone(),
                    expires_at,
                },
            );
            let user = UserInfo::from_username(&acc.username);
            (
                StatusCode::OK,
                Json(ApiResponse::success(LoginResponse { token, user })),
            )
                .into_response()
        }
        None => bad_request("用户名或密码错误"),
    }
}

/// 登出:注销当前会话 token。
pub async fn logout_handler(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
) -> impl IntoResponse {
    state.sessions.write().await.remove(&current.token);
    Json(ApiResponse::success(()))
}

/// 获取当前登录用户信息。
pub async fn user_info_handler(Extension(current): Extension<CurrentUser>) -> impl IntoResponse {
    Json(ApiResponse::success(UserInfo::from_username(
        &current.username,
    )))
}

// 获取网关运行时系统信息(版本、监听端口、启动时间等只读快照)
pub async fn system_info_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(ApiResponse::success((*state.system_info).clone()))
}
