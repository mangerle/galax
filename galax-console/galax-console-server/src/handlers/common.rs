//! 控制台 handler 共享项:错误标记类型、错误响应生成器、内置插件元数据、会话辅助。
//!
//! 各资源 handler 子模块经 `use super::common::*` 引入这些共享项;
//! `load_config_or_err!` 宏定义在 [`crate::handlers`] 根,展开处依赖此处的
//! `internal_server_error`,故使用该宏的子模块需 `use super::common::*`。

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use anyhow::bail;
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString, rand_core::OsRng},
};

use crate::service::ApiResponse;

/// 业务冲突标记错误(重复创建、引用约束等)。
/// 在 modify_all 闭包内以 `anyhow::bail!(ConflictErr(..))` 抛出,
/// 由 [`map_store_err`] 精确 downcast 后映射为 409 Conflict。
#[derive(Debug)]
pub(crate) struct ConflictErr(pub(crate) String);

impl std::fmt::Display for ConflictErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConflictErr {}

/// 目标不存在标记错误,由 [`map_store_err`] 映射为 404。
#[derive(Debug)]
pub(crate) struct NotFoundErr(pub(crate) String);

impl std::fmt::Display for NotFoundErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotFoundErr {}

/// 语义校验失败标记错误(客户端输入不合法:如 MCP 服务 id 字符集非法、
/// OpenAPI 来源为空、关联证书不存在等)。
/// 在 modify_all 闭包内以 `anyhow::bail!(ValidationErr(..))` 抛出,
/// 由 [`map_store_err`] 精确 downcast 后映射为 400 Bad Request,
/// 使前端能拿到具体校验原因而非笼统的 500。
#[derive(Debug)]
pub(crate) struct ValidationErr(pub(crate) String);

impl std::fmt::Display for ValidationErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ValidationErr {}

/// 统一映射配置仓库写入错误:业务冲突 -> 409,目标不存在 -> 404,
/// 语义校验失败 -> 400,其余(IO 失败等) -> 500。
pub(crate) fn map_store_err(e: anyhow::Error) -> Response {
    if let Some(c) = e.downcast_ref::<ConflictErr>() {
        return error_response(StatusCode::CONFLICT, 409, c.0.clone());
    }
    if let Some(n) = e.downcast_ref::<NotFoundErr>() {
        return not_found(n.0.clone());
    }
    if let Some(v) = e.downcast_ref::<ValidationErr>() {
        return bad_request(v.0.clone());
    }
    // 错误详情只进日志,不回显给客户端(可能包含 MySQL 驱动错误/文件路径等内部细节)
    log::error!("写入动态配置失败: {:?}", e);
    internal_server_error("保存动态配置失败")
}

pub(crate) struct BuiltInPluginMeta {
    pub(crate) name: &'static str,
    pub(crate) title: &'static str,
    pub(crate) description: &'static str,
    pub(crate) category: &'static str,
}

pub(crate) const BUILT_IN_PLUGINS: &[BuiltInPluginMeta] = &[
    BuiltInPluginMeta {
        name: "Header",
        title: "Header 头修饰 (Header)",
        description: "在请求或响应的不同阶段，进行追加、设置、覆盖或删除 HTTP 头操作。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "ApiSignature",
        title: "API 签名校验 (ApiSignature)",
        description: "针对客户端请求携带的签名及时间戳进行完整性与合法性校验。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "CircuitBreaker",
        title: "熔断降级 (CircuitBreaker)",
        description: "对异常或响应过慢的路由服务进行主动拦截熔断，避免级联故障雪崩。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "Cors",
        title: "跨域配置 (Cors)",
        description: "为特定的路由或全局服务统一配置跨域资源共享 (CORS) 头访问规则。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "GrayRelease",
        title: "灰度发布 (GrayRelease)",
        description: "通过特定的请求头参数将部分流量智能分流路由到灰度版本物理上游。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "IPRestriction",
        title: "IP 访问控制 (IPRestriction)",
        description: "配置基于单个 IP 或子网 CIDR 的白名单或黑名单访问安全规则拦截。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "RateLimit",
        title: "限流保护 (RateLimit)",
        description: "基于令牌桶与滑动窗口算法限流，支持客户端 IP 或请求头细粒度频次限流。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "Redirect",
        title: "协议重定向 (Redirect)",
        description: "对特定的 HTTP 请求执行包含指定状态码的 URI 协议重定向跳转。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "RequestId",
        title: "链路唯一标识 (RequestId)",
        description: "网关自动为每个传入的 HTTP 请求生成并注入链路唯一跟踪的 Request-ID 头。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "BodySizeLimit",
        title: "Body 大小限制 (BodySizeLimit)",
        description: "流式累计请求体与响应体字节数，超出限额即截断。支持 chunked 请求体，防大 body 滥用与 OOM。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "Mock",
        title: "Mock 固定响应 (Mock)",
        description: "命中路由即短路返回固定状态码、响应体与响应头的模拟响应，支持固定或随机延迟，用于联调占位与容错测试。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "Jwt",
        title: "JWT 鉴权 (Jwt)",
        description: "校验 JWT 签名与 exp/nbf/iss/aud 声明，支持 HMAC/RSA/ECDSA/EdDSA 全算法，并可将指定 claims 注入下游请求头。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "ApiKey",
        title: "API Key 鉴权 (ApiKey)",
        description: "校验请求头或 Query 参数中的 API Key 凭证，通过 $O(1)$ 常数时间哈希比对，支持 Client ID 注入与凭证自动剥离。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "BasicAuth",
        title: "Basic Auth 账密鉴权 (BasicAuth)",
        description: "解析 HTTP 标准 Basic Base64 账密凭证，验证失败返回 401 提示框 Header，支持用户名注入与凭证自动剥离。",
        category: "auth",
    },
    BuiltInPluginMeta {
        name: "FaultInjection",
        title: "故障注入 (FaultInjection)",
        description: "为微服务容错性测试与混沌工程提供按概率注入响应延迟 (Delay) 与 HTTP 错误码短路 (Abort) 的能力。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "TrafficColoration",
        title: "全链路流量染色 (TrafficColoration)",
        description: "基于请求特征或 Header 提取染色标签，进行微服务物理节点软匹配、全链路 Header 透传与无匹配自动降级回退。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "CanarySplit",
        title: "金丝雀按比例切流 (CanarySplit)",
        description: "零 Header 依赖，纯粹按权重百分比进行新老物理节点的概率切流，包含目标节点全灭自动无缝降级与极值短路优化。",
        category: "traffic",
    },
];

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

// ==================== 密码哈希与校验工具 ====================
//
// 以下工具供 auth.rs(登录/初始化)与 users.rs(用户 CRUD)共用,
// 集中在此避免 argon2 逻辑分散。

/// 用 argon2id 哈希密码,返回 PHC 编码字符串(含 per-user salt)。
///
/// argon2 为 CPU/内存密集操作(约 19MB 内存 + 数十毫秒),移入 spawn_blocking
/// 在阻塞线程池执行:直接在 tokio worker 上同步跑会被多 IP 登录洪水占满 worker,
/// 卡死整个控制台(所有 API 请求共用同一批 worker)。
pub(crate) async fn hash_password(password: String) -> anyhow::Result<String> {
    tokio::task::spawn_blocking(move || {
        let salt = SaltString::generate(&mut OsRng);
        let hash = Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map_err(|e| anyhow::anyhow!("密码哈希失败: {e:?}"))?;
        Ok(hash.to_string())
    })
    .await
    .map_err(|e| anyhow::anyhow!("密码哈希任务异常退出: {e:?}"))?
}

/// 用 argon2id 验证密码与 PHC 哈希是否匹配(同样在 spawn_blocking 中执行,
/// 避免验签的数十毫秒 CPU 开销阻塞 tokio worker)。
pub(crate) async fn verify_password(password: String, phc: String) -> bool {
    tokio::task::spawn_blocking(move || {
        let parsed = match PasswordHash::new(&phc) {
            Ok(h) => h,
            Err(_) => return false,
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
    .await
    .unwrap_or(false)
}

/// 不存在用户时执行一次固定盐 argon2 验证(结果必为 false),与真实用户的验证
/// 等开销,抹平"已存在用户慢 / 不存在用户快"的响应时延差,防用户名时序枚举。
/// 固定盐 PHC 仅作开销占位,不参与任何校验逻辑;经 verify_password 同样在
/// spawn_blocking 中执行,调用点不阻塞 worker。
pub(crate) async fn dummy_argon2_verify(password: String) -> bool {
    let dummy_phc = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHRzYWx0c2FsdA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    verify_password(password, dummy_phc.to_string()).await
}

/// 密码强度校验:8-72 位且同时含字母与数字。
///
/// 72 字节为 argon2 输入长度上限(超长直接报错),提前拒绝可在哈希前
/// 拦截超长输入,避免为攻击者构造的超大 payload 白白消耗哈希开销。
pub(crate) fn validate_password_strength(password: &str) -> anyhow::Result<()> {
    if password.len() > 72 {
        bail!("密码长度不能超过 72 字节");
    }
    if password.len() < 8 {
        bail!("密码长度至少 8 位");
    }
    if !password.chars().any(|c| c.is_alphabetic()) || !password.chars().any(|c| c.is_numeric()) {
        bail!("密码必须同时包含字母和数字");
    }
    Ok(())
}

/// 用户名格式校验:3-32 位,仅含 a-zA-Z0-9_-。
pub(crate) fn validate_username_format(username: &str) -> anyhow::Result<()> {
    if !(3..=32).contains(&username.len()) {
        bail!("用户名长度须为 3-32 位");
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("用户名只能包含字母、数字、下划线和中划线");
    }
    Ok(())
}

/// 当前 Unix 秒时间戳。
pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ==================== 登录限流 ====================

/// 登录失败限流器:按用户名 + 客户端 IP 双维度限制滑动窗口内连续失败次数,防暴力破解。
/// 成功登录后清除记录。阈值 30 次/5 分钟(用户名)、20 次/5 分钟(IP)。
pub(crate) struct LoginRateLimiter {
    attempts: Mutex<HashMap<String, Vec<Instant>>>,
    ip_attempts: Mutex<HashMap<String, Vec<Instant>>>,
    max_attempts: usize,
    ip_max_attempts: usize,
    window: Duration,
}

/// 最多追踪的用户名/IP 数,超限即清理,防止攻击者用大量一次性随机用户名
/// 轰炸登录接口导致 HashMap 无限膨胀。
const MAX_TRACKED_USERS: usize = 8192;

impl LoginRateLimiter {
    pub(crate) fn new() -> Self {
        Self {
            attempts: Mutex::new(HashMap::new()),
            ip_attempts: Mutex::new(HashMap::new()),
            max_attempts: 30,
            ip_max_attempts: 20,
            window: Duration::from_secs(300),
        }
    }

    /// 检查该用户名或 IP 是否已被限流(不记录本次尝试)。
    pub(crate) fn is_limited(&self, username: &str, ip: Option<&str>) -> bool {
        let now = Instant::now();
        if let Some(ip) = ip {
            let mut map = self.ip_attempts.lock().unwrap();
            if let Some(entries) = map.get_mut(ip) {
                entries.retain(|t| now.duration_since(*t) < self.window);
                if entries.len() >= self.ip_max_attempts {
                    return true;
                }
            }
        }
        let mut map = self.attempts.lock().unwrap();
        let entries = map.entry(username.to_string()).or_default();
        entries.retain(|t| now.duration_since(*t) < self.window);
        entries.len() >= self.max_attempts
    }

    /// 记录一次失败尝试(用户名 + IP 双维度)。
    pub(crate) fn record_failure(&self, username: &str, ip: Option<&str>) {
        let now = Instant::now();
        if let Some(ip) = ip {
            self.record_one(&self.ip_attempts, ip, now, self.ip_max_attempts);
        }
        self.record_one(&self.attempts, username, now, self.max_attempts);
    }

    /// 单个维度表:清理过期条目;超跟踪上限时截断各 key 的条目到保留上限(保留最新),
    /// 封顶内存。**绝不整表 clear**——那会把受害账号/受害 IP 已累计的失败计数清零,
    /// 攻击者刷一批不存在的用户名即可无限重置限流继续爆破。
    fn record_one(
        &self,
        table: &Mutex<HashMap<String, Vec<Instant>>>,
        key: &str,
        now: Instant,
        keep: usize,
    ) {
        let mut map = table.lock().unwrap();
        if map.len() > MAX_TRACKED_USERS {
            map.retain(|_, entries| {
                entries.retain(|t| now.duration_since(*t) < self.window);
                !entries.is_empty()
            });
            if map.len() > MAX_TRACKED_USERS {
                for entries in map.values_mut() {
                    if entries.len() > keep {
                        entries.drain(..entries.len() - keep);
                    }
                }
            }
        }
        let entries = map.entry(key.to_string()).or_default();
        entries.retain(|t| now.duration_since(*t) < self.window);
        entries.push(now);
    }

    /// 成功登录后清除该用户名的失败记录。
    pub(crate) fn clear(&self, username: &str) {
        let mut map = self.attempts.lock().unwrap();
        map.remove(username);
    }

    /// 成功登录后清除该 IP 的失败记录:IP 桶只增不减时,共享出口 IP 下任一用户
    /// 累计 20 次失败(如改密期反复输错)会把整个网段锁登录 5 分钟(可用性 DoS 面)。
    pub(crate) fn clear_ip(&self, ip: &str) {
        let mut map = self.ip_attempts.lock().unwrap();
        map.remove(ip);
    }
}
