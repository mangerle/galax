use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Query, Request, State},
    http::{Method, StatusCode, header},
    middleware::Next,
    response::Response,
};
use jsonwebtoken::{EncodingKey, Header, decode, encode};
use serde::{Deserialize, Serialize};

use super::common::*;
use crate::admin::NewAuditLog;
use crate::application::security::{dummy_argon2_verify, now_secs, verify_password};
use crate::models::{
    LoginRequest, LoginResponse, SetupRequest, UserDefinition, UserInfo, UserRole,
};
use galax_console_contracts::{NodeSelector, SystemInfo};

use crate::service::AppState;

/// JWT 荷载实体
#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    /// 登录用户名
    pub sub: String,
    /// 用户角色,用于接口鉴权
    pub role: UserRole,
    /// 鉴权到期时间戳(Unix 秒)
    pub exp: u64,
    /// 签发时间戳(Unix 秒)
    pub iat: u64,
}

// ==================== 登录响应工具 ====================

/// 签发 JWT 并组装登录成功响应(登录与首次初始化共用)。
fn issue_login_response(
    username: &str,
    role: UserRole,
    remember: bool,
    encoding_key: &EncodingKey,
    gateway_protocol: &str,
    gateway_port: u16,
) -> ApiResult<LoginResponse> {
    let now = now_secs();
    let ttl_secs = session_ttl(remember).as_secs();
    let claims = Claims {
        sub: username.to_string(),
        role,
        exp: now + ttl_secs,
        iat: now,
    };
    let token = encode(&Header::default(), &claims, encoding_key)
        .map_err(|e| ApiError::internal("控制台内部错误: 无法签发会话 Token", e))?;
    let user_info =
        UserInfo::from_username_and_role(username, role, gateway_protocol, gateway_port);
    ok_json(LoginResponse {
        token,
        user: user_info,
    })
}

async fn resolve_gateway_listen_info(state: &Arc<AppState>) -> (String, u16) {
    match state
        .runtime_view()
        .system_info(&NodeSelector::Latest)
        .await
    {
        Ok(info) => {
            let (protocol, port) = info.gateway_listen_info();
            (protocol.to_string(), port)
        }
        Err(error) => {
            log::warn!("查询节点系统信息失败，使用控制台本地配置兜底: {error}");
            let (protocol, port) = state.system_info.gateway_listen_info();
            (protocol.to_string(), port)
        }
    }
}

async fn record_auth_audit(
    state: &Arc<AppState>,
    username: &str,
    action: &str,
    path: &str,
    status_code: i32,
    detail: &str,
) {
    record_audit_best_effort(
        &state.admin_store,
        NewAuditLog {
            username: username.to_string(),
            action: action.to_string(),
            method: "POST".to_string(),
            path: path.to_string(),
            status_code,
            detail: detail.to_string(),
            created_at: now_secs() as i64,
        },
    )
    .await;
}

// ==================== 认证中间件 ====================

/// 认证中间件:无状态验签 JWT (Authorization: Bearer <token>),通过后注入 [`CurrentUser`]。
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

    match decode::<Claims>(&token, &state.jwt_decoding_key, &state.jwt_validation) {
        Ok(token_data) => {
            // 撤销语义:被删除的用户、被降级的管理员、以及改密前的旧 token 在有效期内
            // 不得继续生效。回查管理端数据库中的用户存在性、角色与最后更新时间(updated_at)。
            let username = token_data.claims.sub;
            let role = token_data.claims.role;
            let iat = token_data.claims.iat;
            let still_valid = check_user_valid(&state, &username, role, iat).await;
            if !still_valid {
                return unauthorized("账号不存在、已改密或权限已变更,请重新登录");
            }
            let current = CurrentUser {
                username: username.clone(),
                role,
            };
            let method = request.method().clone();
            // 嵌套在 /api 下的路由在中间件内 uri 已剥离前缀，审计路径统一补回 /api 前缀
            let nested_path = request.uri().path().to_string();
            let path = format!("/api{nested_path}");
            let mut request = request;
            request.extensions_mut().insert(current);
            let response = next.run(request).await;

            // 受保护写操作写入管理端审计日志；只记录方法/路径/状态码，不记录请求体。
            if matches!(
                method,
                Method::POST | Method::PUT | Method::DELETE | Method::PATCH
            ) {
                let action = audit_action_for_mutation(method.as_str(), &nested_path);
                record_audit_best_effort(
                    &state.admin_store,
                    NewAuditLog {
                        username,
                        action,
                        method: method.to_string(),
                        path,
                        status_code: i32::from(response.status().as_u16()),
                        detail: String::new(),
                        created_at: now_secs() as i64,
                    },
                )
                .await;
            }
            response
        }
        Err(e) => {
            log::warn!("JWT 签名验证失败: {:?}", e);
            unauthorized("登录已过期或凭证无效,请重新登录")
        }
    }
}

/// 校验用户记录与令牌声明是否一致（存在、角色未变、且签发时刻不早于最近改密/改角色时间）。
fn is_user_record_valid(user: Option<&UserDefinition>, role: UserRole, iat: u64) -> bool {
    user.is_some_and(|user| user.role == role && (iat as i64) >= user.updated_at)
}

/// 鉴权回查管理端数据库：管理请求 QPS 低，直接查库保证删除/改密/降级后尽快失效。
/// 数据库故障时按 fail-closed 拒绝放行并递增指标，防止异常期间旧令牌绕过撤销检查。
async fn check_user_valid(state: &Arc<AppState>, username: &str, role: UserRole, iat: u64) -> bool {
    match state.admin_store.find_user(username).await {
        Ok(user) => is_user_record_valid(user.as_ref(), role, iat),
        Err(error) => {
            log::error!("鉴权回查管理端数据库失败，按 fail-closed 策略拒绝放行: {error}");
            state.metrics.record_auth_fail_closed();
            false
        }
    }
}

/// 管理员鉴权中间件:校验当前用户角色为 admin,否则 403。挂在用户管理路由组上。
pub async fn require_admin(
    Extension(current): Extension<CurrentUser>,
    request: Request,
    next: Next,
) -> Response {
    if current.role != UserRole::Admin {
        return error_response(StatusCode::FORBIDDEN, 403, "需要管理员权限");
    }
    next.run(request).await
}

// ==================== 首次初始化 ====================

/// 查询控制台初始化状态。前端据此判断显示引导页或登录页。
pub async fn setup_status_handler(
    State(state): State<Arc<AppState>>,
) -> ApiResult<serde_json::Value> {
    let initialized = state
        .admin_store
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
        .admin_store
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
    issue_login_response(
        &payload.username,
        UserRole::Admin,
        false,
        &state.jwt_encoding_key,
        &proto,
        port,
    )
}

// ==================== API 路由处理器 ====================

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
        .admin_store
        .is_login_limited(&payload.username, client_ip.as_deref(), now)
        .await
        .map_err(|error| ApiError::internal("登录限流存储不可用", error))?;
    if limited {
        return Err(ApiError::too_many_requests("登录尝试过于频繁,请稍后再试"));
    }

    let user = state
        .admin_store
        .find_user(&payload.username)
        .await
        .map_err(|error| ApiError::internal("读取用户存储失败", error))?;
    match user {
        Some(user)
            if verify_password(payload.password.clone(), user.password_hash.clone()).await =>
        {
            if let Err(error) = state
                .admin_store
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
            issue_login_response(
                &user.username,
                user.role,
                payload.remember,
                &state.jwt_encoding_key,
                &proto,
                port,
            )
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
        .admin_store
        .record_login_failure(username, ip, now)
        .await
    {
        log::warn!("记录登录失败限流数据失败(username={username}): {error}");
    }
}

/// 登出:无状态客户端登出（客户端清除 Token 即可）。
pub async fn logout_handler() -> ApiResult<()> {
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
    let mut info = match state.runtime_view().system_info(&query.selector()).await {
        Ok(info) => info,
        Err(error) => {
            log::warn!("查询节点运行态系统信息失败，回退控制台本地配置快照: {error}");
            (*state.system_info).clone()
        }
    };
    if let Ok(config) = state.load_config_cached().await {
        let mut types: std::collections::BTreeSet<String> =
            info.discovery_types.iter().cloned().collect();
        for source in &config.discovery_sources {
            if source.is_enabled() {
                types.insert(source.type_name().to_string());
            }
        }
        info.discovery_types = types.into_iter().collect();
    }
    ok_json(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_user(updated_at: i64) -> UserDefinition {
        UserDefinition {
            username: "Admin".to_string(),
            role: UserRole::Admin,
            password_hash: "$argon2id$dummy".to_string(),
            created_at: 1000,
            updated_at,
        }
    }

    #[test]
    fn test_is_user_record_valid_revokes_token_issued_before_password_change() {
        let user = sample_user(2000);
        assert!(!is_user_record_valid(Some(&user), UserRole::Admin, 1999));
        assert!(is_user_record_valid(Some(&user), UserRole::Admin, 2000));
        assert!(is_user_record_valid(Some(&user), UserRole::Admin, 2001));
        assert!(!is_user_record_valid(Some(&user), UserRole::User, 2001));
        assert!(!is_user_record_valid(None, UserRole::Admin, 2001));
    }
}
