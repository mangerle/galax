//! 会话登录/登出、当前用户信息与系统信息接口。

use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Query, State},
};

use super::super::common::*;
use super::{
    IssueLoginParams, issue_login_response, record_auth_audit, resolve_gateway_listen_info,
};
use crate::application::security::{dummy_argon2_verify, now_secs, verify_password};
use crate::models::{LoginRequest, LoginResponse, UserInfo};
use crate::service::AppState;
use galax_common::SystemInfo;

/// 登录:校验账号密码(argon2id 验签),无状态签发 JWT token。
pub async fn login_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(payload): Json<LoginRequest>,
) -> ApiResult<LoginResponse> {
    // argon2 输入长度上限 72 字节:超长密码直接 400,不进入哈希/限流流程
    if payload.password.len() > 72 {
        return Err(ApiError::bad_request("密码长度不能超过 72 字节"));
    }
    // 用户名长度上限：限流键写入数据库前限制长度，防止超长键放大存储。
    if payload.username.len() > 64 {
        return Err(ApiError::bad_request("用户名格式非法"));
    }
    let client_ip = Some(addr.ip().to_string());
    let now = now_secs() as i64;
    let limited = state
        .login_limit_store
        .is_login_limited(&payload.username, client_ip.as_deref(), now)
        .await
        .map_err(|error| ApiError::internal("登录限流存储不可用", error))?;
    if limited {
        return Err(ApiError::too_many_requests("登录尝试过于频繁,请稍后再试"));
    }

    let _argon2_permit = state
        .login_argon2_semaphore
        .try_acquire()
        .map_err(|_| ApiError::too_many_requests("登录校验并发繁忙,请稍后再试"))?;

    let user = state
        .user_store
        .find_user(&payload.username)
        .await
        .map_err(|error| ApiError::internal("读取用户存储失败", error))?;
    match user {
        Some(user)
            if verify_password(payload.password.clone(), user.password_hash.clone()).await =>
        {
            drop(_argon2_permit);
            if let Err(error) = state
                .login_limit_store
                .clear_login_limits(&user.username, client_ip.as_deref())
                .await
            {
                log::warn!("清理登录失败记录失败(username={}): {error}", user.username);
            }
            record_auth_audit(
                &state,
                &user.username,
                "login_success",
                "/api/session/login",
                200,
                "",
            )
            .await;
            let (proto, port) = resolve_gateway_listen_info(&state).await;
            issue_login_response(IssueLoginParams {
                username: &user.username,
                role: user.role,
                token_version: user.token_version,
                remember: payload.remember,
                encoding_key: &state.jwt_encoding_key,
                gateway_protocol: &proto,
                gateway_port: port,
            })
        }
        // 用户不存在与密码错误返回相同消息，防止用户名枚举；两条失败路径都恰好执行一次
        // argon2 验证（用户不存在时使用固定盐 dummy 验证），避免时延区分用户是否存在。
        Some(_) => {
            record_login_failure(&state, &payload.username, client_ip.as_deref(), now).await;
            record_auth_audit(
                &state,
                &payload.username,
                "login_failed",
                "/api/session/login",
                401,
                "密码错误",
            )
            .await;
            Err(ApiError::unauthorized("用户名或密码错误"))
        }
        None => {
            let _ = dummy_argon2_verify(payload.password.clone()).await;
            record_login_failure(&state, &payload.username, client_ip.as_deref(), now).await;
            record_auth_audit(
                &state,
                &payload.username,
                "login_failed",
                "/api/session/login",
                401,
                "用户不存在或密码错误",
            )
            .await;
            Err(ApiError::unauthorized("用户名或密码错误"))
        }
    }
}

async fn record_login_failure(state: &Arc<AppState>, username: &str, ip: Option<&str>, now: i64) {
    if let Err(error) = state
        .login_limit_store
        .record_login_failure(username, ip, now)
        .await
    {
        log::warn!("记录登录失败限流数据失败(username={username}): {error}");
    }
}

/// 登出:递增用户令牌版本号，立即撤销服务端该用户全部既有 JWT 会话。
pub async fn logout_handler(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
) -> ApiResult<()> {
    state
        .user_store
        .revoke_tokens(&current.username, now_secs() as i64)
        .await
        .map_err(|error| ApiError::internal("撤销用户会话令牌失败", error))?;
    ok_json(())
}

/// 获取当前登录用户信息。
pub async fn user_info_handler(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
) -> ApiResult<UserInfo> {
    let (proto, port) = resolve_gateway_listen_info(&state).await;
    ok_json(UserInfo::from_username_and_role(
        &current.username,
        current.role,
        &proto,
        port,
    ))
}

/// 获取网关运行时系统信息(版本、监听端口、启动时间等只读快照，并实时合并动态服务发现源类型)
pub async fn system_info_handler(
    State(state): State<Arc<AppState>>,
    Query(query): Query<NodeSelectionQuery>,
) -> ApiResult<SystemInfo> {
    let mut info = match state.runtime_client().system_info(&query.selector()).await {
        Ok(info) => info,
        Err(error) => {
            log::warn!("查询节点运行态系统信息失败，回退控制台本地配置快照: {error}");
            (*state.system_info).clone()
        }
    };
    let config = state.load_config_cached();
    let mut types: std::collections::BTreeSet<String> =
        info.discovery_types.iter().cloned().collect();
    for source in &config.discovery_sources {
        if source.is_enabled() {
            types.insert(source.type_name().to_string());
        }
    }
    info.discovery_types = types.into_iter().collect();
    ok_json(info)
}
