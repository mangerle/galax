use std::sync::Arc;
use std::time::SystemTime;

use axum::{
    Extension, Json,
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};

use super::common::*;
use crate::models::{LoginRequest, LoginResponse, UserInfo};
use crate::service::{ApiResponse, AppState};

/// JWT 荷载实体
#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    /// 登录用户名
    pub sub: String,
    /// 鉴权到期时间戳(Unix 秒)
    pub exp: u64,
    /// 签发时间戳(Unix 秒)
    pub iat: u64,
}

/// 认证中间件:无状态解密与验签 JWT (Authorization: Bearer <token>),通过后注入 [`CurrentUser`]。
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

    let validation = Validation::default();
    let decoding_key = DecodingKey::from_secret(&state.jwt_secret);

    match decode::<Claims>(&token, &decoding_key, &validation) {
        Ok(token_data) => {
            let current = CurrentUser {
                username: token_data.claims.sub,
                token,
            };
            let mut request = request;
            request.extensions_mut().insert(current);
            next.run(request).await
        }
        Err(e) => {
            log::warn!("JWT 签名验证失败: {:?}", e);
            unauthorized("登录已过期或凭证无效,请重新登录")
        }
    }
}

// ==================== API 路由处理器 ====================

/// 登录:校验账号密码,无状态签发 JWT token。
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
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let ttl_secs = session_ttl(payload.remember).as_secs();
            let claims = Claims {
                sub: acc.username.clone(),
                exp: now + ttl_secs,
                iat: now,
            };

            let encoding_key = EncodingKey::from_secret(&state.jwt_secret);
            let token = match encode(&Header::default(), &claims, &encoding_key) {
                Ok(t) => t,
                Err(e) => {
                    log::error!("签发 JWT Token 失败: {:?}", e);
                    return internal_server_error("控制台内部错误: 无法签发会话 Token");
                }
            };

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

/// 登出:无状态客户端登出（客户端清除 Token 即可）。
pub async fn logout_handler() -> impl IntoResponse {
    Json(ApiResponse::success(()))
}

/// 获取当前登录用户信息。
pub async fn user_info_handler(Extension(current): Extension<CurrentUser>) -> impl IntoResponse {
    Json(ApiResponse::success(UserInfo::from_username(
        &current.username,
    )))
}

/// 获取网关运行时系统信息(版本、监听端口、启动时间等只读快照)
pub async fn system_info_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(ApiResponse::success((*state.system_info).clone()))
}
