use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::Response,
};
use jsonwebtoken::{EncodingKey, Header, decode, encode};
use serde::{Deserialize, Serialize};

use super::common::*;
use crate::application::security::{dummy_argon2_verify, now_secs, verify_password};
use crate::models::{LoginRequest, LoginResponse, SetupRequest, UserInfo};
use crate::service::{AppState, SystemInfo};
use galax_model::UserRole;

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
            // 不得继续生效。回查当前配置中的用户存在性、角色与最后更新时间(updated_at)。
            let username = token_data.claims.sub;
            let role = token_data.claims.role;
            let iat = token_data.claims.iat;
            let still_valid = check_user_valid(&state, &username, role, iat).await;
            if !still_valid {
                return unauthorized("账号不存在、已改密或权限已变更,请重新登录");
            }
            let current = CurrentUser { username, role };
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

/// 校验证书签发快照与当前用户列表是否一致（存在、角色未变、且签发时刻不早于最近改密/改角色时间）。
fn is_user_record_valid(
    users: &[galax_model::UserDefinition],
    username: &str,
    role: UserRole,
    iat: u64,
) -> bool {
    users
        .iter()
        .find(|u| u.username.eq_ignore_ascii_case(username))
        .is_some_and(|u| u.role == role && (iat as i64) >= u.updated_at)
}

/// 鉴权回查:统一复用配置仓库的权威共享快照，
/// 校验用户存在、角色未变且令牌签发时刻不早于最近改密/变更时间。
///
/// - 配置源瞬时故障时，若已有内存快照则继续校验该快照；若连快照都没有则 fail-closed 拒绝放行并递增告警指标，
///   防止存储异常期间已吊销或已删除账号的令牌绕过撤销检查。
async fn check_user_valid(state: &Arc<AppState>, username: &str, role: UserRole, iat: u64) -> bool {
    let cfg = match state.load_config_cached().await {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            log::warn!(
                "鉴权回查读取配置失败,尝试使用历史快照(存储瞬时故障): {:?}",
                e
            );
            state.config_store.snapshot()
        }
    };
    match cfg {
        Some(cfg) => is_user_record_valid(&cfg.admin().users, username, role, iat),
        None => {
            log::error!("鉴权回查读取配置失败且无历史快照，按 fail-closed 策略拒绝放行");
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
    // 读取配置仓库维护的权威共享快照:本端点为公开无鉴权端点(无任何限流),
    // 避免每次请求全量加载与解析配置，也避免写后 TTL 窗口导致初始化状态滞后。
    let config = state
        .load_config_cached()
        .await
        .map_err(|e| ApiError::internal("读取配置失败", e))?;
    let initialized = !config.admin().users.is_empty();
    ok_json(serde_json::json!({ "initialized": initialized }))
}

/// 首次初始化:设置首个管理员密码。仅在 users 为空(未初始化)时可调,否则 409。
/// 不限制来源 IP(见 docs/console_auth_design.md §6.1 抢占窗口风险标注)。
pub async fn setup_init_handler(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<SetupRequest>,
) -> ApiResult<LoginResponse> {
    let app = state.user_app();
    let users = app
        .list()
        .await
        .map_err(|e| ApiError::internal("读取配置失败", e))?;
    if !users.is_empty() {
        return Err(ApiError::conflict("控制台已初始化,请使用登录接口"));
    }
    // 并发闸:限制 setup/init 并发,缓解未初始化期间 argon2 哈希被疯狂调用的 CPU/内存 DoS。
    // 仅在未初始化窗口生效,初始化完成后接口返回 409 不再占用配额。
    let _permit = state
        .setup_semaphore
        .acquire()
        .await
        .map_err(|e| ApiError::internal("初始化服务暂不可用", e))?;
    app.initialize_admin(payload.username.clone(), payload.password)
        .await?;
    let (proto, port) = state.system_info.gateway_listen_info();
    issue_login_response(
        &payload.username,
        UserRole::Admin,
        false,
        &state.jwt_encoding_key,
        proto,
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
    // argon2 输入长度上限 72 字节:超长密码直接 400,不进入哈希/限流流程,
    // 拒绝攻击者用超大 payload 消耗哈希开销
    if payload.password.len() > 72 {
        return Err(ApiError::bad_request("密码长度不能超过 72 字节"));
    }
    // 用户名长度上限:LoginRateLimiter 以用户名原文为 HashMap key,数量上限
    // (8192)只约束 key 数不约束 key 大小——axum body 上限 2MB,攻击者可用
    // 一次性超长用户名刷失败记录,把跟踪表稳态撑到 GB 级(内存耗尽 DoS)。
    // 配置层强制用户名 3-32 位(validate_users),64 上限覆盖全部合法用户。
    if payload.username.len() > 64 {
        return Err(ApiError::bad_request("用户名格式非法"));
    }
    // 登录限流:用户名 + IP 双维度,任一维度连续失败超过阈值即拒绝
    let client_ip = Some(addr.ip().to_string());
    if state
        .login_limiter
        .is_limited(&payload.username, client_ip.as_deref())
    {
        return Err(ApiError::too_many_requests("登录尝试过于频繁,请稍后再试"));
    }
    // 登录为公开可洪泛端点，直接读取配置仓库的权威共享快照，避免全量解析
    // 占满阻塞线程池；用户写入成功后快照与通知在同一提交管线内同步更新。
    let config = state
        .load_config_cached()
        .await
        .map_err(|e| ApiError::internal("读取配置失败", e))?;
    // 登录匹配与创建时的大小写不敏感去重语义一致:注册 \"Admin\" 后
    // \"admin\" 也应能登录(用户名本身不区分大小写,DNS/邮箱惯例)
    let user = config
        .admin()
        .users
        .iter()
        .find(|u| u.username.eq_ignore_ascii_case(&payload.username));
    match user {
        Some(u) if verify_password(payload.password.clone(), u.password_hash.clone()).await => {
            state.login_limiter.clear(&payload.username);
            if let Some(ip) = &client_ip {
                state.login_limiter.clear_ip(ip);
            }
            let (proto, port) = state.system_info.gateway_listen_info();
            issue_login_response(
                &u.username,
                u.role,
                payload.remember,
                &state.jwt_encoding_key,
                proto,
                port,
            )
        }
        // 用户不存在与密码错误返回相同消息,防止用户名枚举;
        // 两条失败路径都必须**恰好一次** argon2 验证:用户不存在时执行一次
        // 固定盐 dummy 验证;密码错误分支直接复用真实验证的失败结果,不再
        // 叠加 dummy——否则真实用户输错密码 = 验证 + dummy = 双倍开销,
        // 攻击者按响应时延即可区分「存在用户(约 2x)」与「不存在用户(1x)」,
        // dummy 抹平时延的设计被自己的实现破坏。
        Some(_) => {
            state
                .login_limiter
                .record_failure(&payload.username, client_ip.as_deref());
            Err(ApiError::unauthorized("用户名或密码错误"))
        }
        None => {
            let _ = dummy_argon2_verify(payload.password.clone()).await;
            state
                .login_limiter
                .record_failure(&payload.username, client_ip.as_deref());
            Err(ApiError::unauthorized("用户名或密码错误"))
        }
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
    let (proto, port) = state.system_info.gateway_listen_info();
    ok_json(UserInfo::from_username_and_role(
        &current.username,
        current.role,
        proto,
        port,
    ))
}

/// 获取网关运行时系统信息(版本、监听端口、启动时间等只读快照，并实时合并动态服务发现源类型)
pub async fn system_info_handler(State(state): State<Arc<AppState>>) -> ApiResult<SystemInfo> {
    let mut info = (*state.system_info).clone();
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

    fn sample_user(updated_at: i64) -> galax_model::UserDefinition {
        galax_model::UserDefinition {
            username: "Admin".to_string(),
            role: UserRole::Admin,
            password_hash: "$argon2id$dummy".to_string(),
            created_at: 1000,
            updated_at,
        }
    }

    #[test]
    fn test_is_user_record_valid_revokes_token_issued_before_password_change() {
        let users = vec![sample_user(2000)];
        // 改密前签发的 token (iat=1999 < updated_at=2000) 必须被吊销
        assert!(!is_user_record_valid(
            &users,
            "admin",
            UserRole::Admin,
            1999
        ));
        // 改密同秒或之后签发的 token (iat >= updated_at) 应放行（且用户名大小写不敏感）
        assert!(is_user_record_valid(&users, "admin", UserRole::Admin, 2000));
        assert!(is_user_record_valid(&users, "Admin", UserRole::Admin, 2001));
        // 角色降级不匹配应拒绝
        assert!(!is_user_record_valid(&users, "admin", UserRole::User, 2001));
    }
}
