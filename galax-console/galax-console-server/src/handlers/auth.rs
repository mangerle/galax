use std::sync::Arc;

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};

use super::common::*;
use crate::models::{LoginRequest, LoginResponse, SetupRequest, UserInfo};
use crate::service::{ApiResponse, AppState};
use galax_common::UserRole;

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

/// 首次初始化时 users 已非空的标记错误。
/// setup_init 在 modify_all 闭包内权威复检时 bail 此类型,handler 据此 downcast
/// 返回 409(已初始化),区别于其它写入失败(500)。闭包返回 Err 会令 modify_all
/// 整体回滚(不 validate、不落盘、不 bump_version),File/Nacos/MySQL 三后端一致。
#[derive(Debug)]
struct AlreadyInitialized;
impl std::fmt::Display for AlreadyInitialized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("控制台已初始化")
    }
}
impl std::error::Error for AlreadyInitialized {}

// ==================== 登录响应工具 ====================

/// 签发 JWT 并组装登录成功响应(登录与首次初始化共用)。
fn issue_login_response(
    username: &str,
    role: UserRole,
    remember: bool,
    jwt_secret: &[u8],
    gateway_protocol: &str,
    gateway_port: u16,
) -> Response {
    let now = now_secs();
    let ttl_secs = session_ttl(remember).as_secs();
    let claims = Claims {
        sub: username.to_string(),
        role,
        exp: now + ttl_secs,
        iat: now,
    };
    let encoding_key = EncodingKey::from_secret(jwt_secret);
    match encode(&Header::default(), &claims, &encoding_key) {
        Ok(token) => {
            let user_info =
                UserInfo::from_username_and_role(username, role, gateway_protocol, gateway_port);
            (
                StatusCode::OK,
                Json(ApiResponse::success(LoginResponse {
                    token,
                    user: user_info,
                })),
            )
                .into_response()
        }
        Err(e) => {
            log::error!("签发 JWT Token 失败: {:?}", e);
            internal_server_error("控制台内部错误: 无法签发会话 Token")
        }
    }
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

    let validation = Validation::default();
    let decoding_key = DecodingKey::from_secret(&state.jwt_secret);

    match decode::<Claims>(&token, &decoding_key, &validation) {
        Ok(token_data) => {
            // 撤销语义:被删除的用户、被降级的管理员,其旧 token 在有效期内不得继续
            // 生效。无状态 JWT 无法主动吊销,这里回查当前配置中的用户存在性与角色。
            let username = token_data.claims.sub;
            let role = token_data.claims.role;
            let still_valid = check_user_valid(&state, &username, role).await;
            if !still_valid {
                return unauthorized("账号不存在或已被停用,请重新登录");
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

lazy_static::lazy_static! {
    /// 鉴权回查因存储故障而放行(撤销检查暂时失效)的累计次数。
    /// fail-open 是显式设计权衡,但必须可告警——存储故障期间被删除/降级的
    /// 用户(含 admin)token 持续有效,仅有 warn 日志时运维无感知,指标
    /// 让「故障期间放开权限」在监控上可见、可配置告警。
    static ref AUTH_FAIL_OPEN_TOTAL: prometheus::IntCounter = prometheus::register_int_counter!(
        "galax_console_auth_fail_open_total",
        "鉴权回查因存储故障放行次数(撤销检查暂时失效)"
    )
    .expect("注册 galax_console_auth_fail_open_total 指标失败");
}

/// 鉴权回查:用户存在且角色未变则通过。
///
/// - 用户快照带 5s TTL 缓存,避免每个 API 请求都触发一次全量配置加载
///   (File=读文件解析 / Nacos=HTTP / MySQL=查询,前端并发请求会放大为持续存储负载);
/// - 配置源瞬时故障时**放行**本次请求(撤销检查暂时失效,验签本身已通过):
///   否则一次可恢复的存储抖动会把所有在线会话打成 401,前端清 token 全员登出,
///   且登录接口同样因读配置失败而 500,控制台整体不可用。
async fn check_user_valid(state: &Arc<AppState>, username: &str, role: UserRole) -> bool {
    use std::time::{Duration, Instant};
    const CACHE_TTL: Duration = Duration::from_secs(5);

    // 1. 尝试命中 TTL 缓存
    let snapshot: Option<Vec<galax_common::UserDefinition>> = {
        let cache = state.user_cache.lock();
        cache
            .as_ref()
            .filter(|(ts, _)| ts.elapsed() < CACHE_TTL)
            .map(|(_, users)| users.clone())
    };
    let users: Option<Vec<galax_common::UserDefinition>> = match snapshot {
        Some(users) => Some(users),
        None => match state.config_store.load_config().await {
            Ok(cfg) => {
                let users = cfg.users;
                let snapshot = users.clone();
                *state.user_cache.lock() = Some((Instant::now(), snapshot));
                Some(users)
            }
            Err(e) => {
                log::warn!("鉴权回查读取配置失败,本次请求放行(存储瞬时故障): {:?}", e);
                // 有过期快照用之;无快照则放行
                let expired = state
                    .user_cache
                    .lock()
                    .as_ref()
                    .map(|(_, users)| users.clone());
                if expired.is_none() {
                    AUTH_FAIL_OPEN_TOTAL.inc();
                }
                expired
            }
        },
    };
    match users {
        Some(users) => users
            .iter()
            .find(|u| u.username == username)
            .map(|u| u.role == role)
            .unwrap_or(false),
        None => {
            // 存储故障且无任何快照:放行(撤销检查暂时失效,指标可告警)
            AUTH_FAIL_OPEN_TOTAL.inc();
            true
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
pub async fn setup_status_handler(State(state): State<Arc<AppState>>) -> Response {
    // 走短 TTL 配置快照缓存:本端点为公开无鉴权端点(无任何限流),旧实现每次
    // 请求全量加载配置(File 后端大配置解析可达秒级),洪泛可占满 spawn_blocking
    // 池并放大存储负载。写路径成功后会显式失效缓存,初始化状态最多滞后 500ms。
    let initialized = match state.load_config_cached().await {
        Ok(config) => !config.users.is_empty(),
        Err(e) => {
            log::error!("查询初始化状态时读取动态配置失败: {:?}", e);
            return internal_server_error("读取配置失败");
        }
    };
    Json(ApiResponse::success(
        serde_json::json!({ "initialized": initialized }),
    ))
    .into_response()
}

/// 首次初始化:设置首个管理员密码。仅在 users 为空(未初始化)时可调,否则 409。
/// 不限制来源 IP(见 docs/console_auth_design.md §6.1 抢占窗口风险标注)。
pub async fn setup_init_handler(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<SetupRequest>,
) -> Response {
    // 乐观检查:已初始化则直接 409,避免无谓取全局行锁。
    // 权威检查在下方 modify_all 闭包内完成,消除"检查与写入"之间的 TOCTOU。
    match state.config_store.load_config().await {
        Ok(config) if !config.users.is_empty() => {
            return error_response(StatusCode::CONFLICT, 409, "控制台已初始化,请使用登录接口");
        }
        Ok(_) => {}
        Err(e) => {
            log::error!("读取动态配置失败: {:?}", e);
            return internal_server_error("读取配置失败");
        }
    }
    if let Err(e) = validate_username_format(&payload.username) {
        return bad_request(e.to_string());
    }
    if let Err(e) = validate_password_strength(&payload.password) {
        return bad_request(e.to_string());
    }
    // 并发闸:限制 setup/init 并发,缓解未初始化期间 argon2 哈希被疯狂调用的 CPU/内存 DoS。
    // 仅在未初始化窗口生效,初始化完成后接口返回 409 不再占用配额。
    let _permit = match state.setup_semaphore.acquire().await {
        Ok(p) => p,
        Err(_) => return internal_server_error("初始化服务暂不可用"),
    };
    let now = now_secs() as i64;
    let password_hash = match hash_password(payload.password.clone()).await {
        Ok(h) => h,
        Err(e) => {
            log::error!("哈希初始管理员密码失败: {:?}", e);
            return internal_server_error("初始化失败");
        }
    };
    let user = galax_common::UserDefinition {
        username: payload.username.clone(),
        role: UserRole::Admin,
        password_hash,
        created_at: now,
        updated_at: now,
    };
    // 闭包内权威复检 + 写入同事务:users 非空时返回 Err(AlreadyInitialized) 触发回滚 -> 409。
    // 闭包返回 Ok 后由 modify_all 调 config.validate()(含 validate_users)兜底校验。
    let result = state
        .config_store
        .modify_all(Box::new(|cfg| -> anyhow::Result<()> {
            if !cfg.users.is_empty() {
                return Err(AlreadyInitialized.into());
            }
            cfg.users.push(user);
            Ok(())
        }))
        .await;
    match result {
        Ok(()) => {
            // 用户快照缓存失效:初始化成功立即生效,避免新管理员最长 5s 内
            // 登录成功但 API 请求仍 401(缓存的用户列表不含新用户)
            *state.user_cache.lock() = None;
            // 配置快照缓存一并失效:写入成功,下一次读立即可见
            state.invalidate_config_cache();
            let (proto, port) = state.system_info.gateway_listen_info();
            issue_login_response(
                &payload.username,
                UserRole::Admin,
                false,
                &state.jwt_secret,
                proto,
                port,
            )
        }
        Err(e) if e.downcast_ref::<AlreadyInitialized>().is_some() => {
            error_response(StatusCode::CONFLICT, 409, "控制台已初始化,请使用登录接口")
        }
        Err(e) => {
            log::error!("写入初始管理员账户失败: {:?}", e);
            map_store_err(e)
        }
    }
}

// ==================== API 路由处理器 ====================

/// 登录:校验账号密码(argon2id 验签),无状态签发 JWT token。
pub async fn login_handler(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(payload): Json<LoginRequest>,
) -> Response {
    // argon2 输入长度上限 72 字节:超长密码直接 400,不进入哈希/限流流程,
    // 拒绝攻击者用超大 payload 消耗哈希开销
    if payload.password.len() > 72 {
        return bad_request("密码长度不能超过 72 字节");
    }
    // 用户名长度上限:LoginRateLimiter 以用户名原文为 HashMap key,数量上限
    // (8192)只约束 key 数不约束 key 大小——axum body 上限 2MB,攻击者可用
    // 一次性超长用户名刷失败记录,把跟踪表稳态撑到 GB 级(内存耗尽 DoS)。
    // 配置层强制用户名 3-32 位(validate_users),64 上限覆盖全部合法用户。
    if payload.username.len() > 64 {
        return bad_request("用户名格式非法");
    }
    // 登录限流:用户名 + IP 双维度,任一维度连续失败超过阈值即拒绝
    let client_ip = Some(addr.ip().to_string());
    if state
        .login_limiter
        .is_limited(&payload.username, client_ip.as_deref())
    {
        return error_response(
            StatusCode::TOO_MANY_REQUESTS,
            429,
            "登录尝试过于频繁,请稍后再试",
        );
    }
    // 走短 TTL 配置快照缓存:登录为公开可洪泛端点,旧实现每次请求全量加载
    // 配置(File 大配置解析可达秒级),攻击流量可占满 spawn_blocking 池。
    // 用户写路径成功后会显式失效缓存,新建/停用用户最多滞后 500ms 可见。
    let config = match state.load_config_cached().await {
        Ok(c) => c,
        Err(e) => {
            log::error!("读取动态配置失败: {:?}", e);
            return internal_server_error("读取配置失败");
        }
    };
    // 登录匹配与创建时的大小写不敏感去重语义一致:注册 \"Admin\" 后
    // \"admin\" 也应能登录(用户名本身不区分大小写,DNS/邮箱惯例)
    let user = config
        .users
        .iter()
        .find(|u| u.username.eq_ignore_ascii_case(&payload.username));
    match user {
        Some(u) if verify_password(payload.password.clone(), u.password_hash.clone()).await => {
            state.login_limiter.clear(&payload.username);
            if let Some(ip) = &client_ip {
                state.login_limiter.clear_ip(ip);
            }
            {
                let (proto, port) = state.system_info.gateway_listen_info();
                issue_login_response(
                    &u.username,
                    u.role,
                    payload.remember,
                    &state.jwt_secret,
                    proto,
                    port,
                )
            }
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
            unauthorized("用户名或密码错误")
        }
        None => {
            let _ = dummy_argon2_verify(payload.password.clone()).await;
            state
                .login_limiter
                .record_failure(&payload.username, client_ip.as_deref());
            unauthorized("用户名或密码错误")
        }
    }
}

/// 登出:无状态客户端登出（客户端清除 Token 即可）。
pub async fn logout_handler() -> impl IntoResponse {
    Json(ApiResponse::success(()))
}

/// 获取当前登录用户信息。
pub async fn user_info_handler(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<CurrentUser>,
) -> impl IntoResponse {
    let (proto, port) = state.system_info.gateway_listen_info();
    Json(ApiResponse::success(UserInfo::from_username_and_role(
        &current.username,
        current.role,
        proto,
        port,
    )))
}

/// 获取网关运行时系统信息(版本、监听端口、启动时间等只读快照)
pub async fn system_info_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(ApiResponse::success((*state.system_info).clone()))
}
