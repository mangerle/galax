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
    BuiltInPluginMeta {
        name: "TrafficMirror",
        title: "流量镜像 (TrafficMirror)",
        description: "将线上真实请求异步复制一份发送给影子测试服务，支持采样率与请求体镜像，主链路零阻塞。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "RequestValidator",
        title: "请求体 Schema 校验 (RequestValidator)",
        description: "根据配置的 JSON Schema 严格校验下游请求体，拦截非法数据并返回详细的错误路径与信息。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "WafLite",
        title: "轻量应用防火墙 (WafLite)",
        description: "深度扫描 URI 路径、参数、请求头与请求体，高效拦截 SQL 注入、XSS、目录穿越、命令注入等常见攻击。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "ResponseCache",
        title: "响应缓存 (ResponseCache)",
        description: "在网关层对可缓存的 HTTP 响应进行 LRU 缓存，支持 Cache-Control、ETag 协商与 Query 排序区分。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "Compression",
        title: "响应动态压缩 (Compression)",
        description: "根据客户端 Accept-Encoding 请求头，对上游文本响应体动态执行 Gzip/Brotli/Zstd 压缩，节省网络带宽。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "RequestTransform",
        title: "请求体转换 (RequestTransform)",
        description: "对下游 JSON 请求体执行字段级的增删修改与重命名，实现接口协议适配与参数映射。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "ResponseTransform",
        title: "响应体转换 (ResponseTransform)",
        description: "对上游 JSON 响应体执行字段级脱敏、重构、增删与重命名，实现统一响应结构与敏感数据擦除。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "TimeBasedAccess",
        title: "时段访问控制 (TimeBasedAccess)",
        description: "按指定时区和星期几控制路由的时间访问窗口，实现业务维护期阻断或仅在工作时间开放接口。",
        category: "security",
    },
    BuiltInPluginMeta {
        name: "DebugHeaders",
        title: "调试响应头注入 (DebugHeaders)",
        description: "当请求携带指定的调试请求头时，在响应头注入网关路由 ID、命中插件、处理耗时与上游等调试诊断元数据。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "ConcurrencyLimit",
        title: "并发限制 (ConcurrencyLimit)",
        description: "限制同一时刻网关处理中的在途并发请求数，支持全局和客户端 IP 两种维度，超限快速失败保护后端。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "RequestDecompression",
        title: "请求体解压 (RequestDecompression)",
        description: "自动解压客户端压缩上传的 Gzip/Brotli/Zstd 请求体，内嵌解压大小与膨胀比例校验以防御 Zip Bomb 拒绝服务攻击。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "AdaptiveConcurrency",
        title: "自适应过载保护 (AdaptiveConcurrency)",
        description: "基于 BBR 延迟梯度与 CPU 硬件水位动态调整在途并发上限，过载时依据优先级自动丢弃次要流量保护核心业务。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "TrafficLane",
        title: "全链路流量泳道 (TrafficLane)",
        description: "基于多维业务规则动态计算目标泳道、自动注入 W3C Baggage 透传头，并提供多级级联降级无损回退能力。",
        category: "traffic",
    },
    BuiltInPluginMeta {
        name: "GrpcGovernance",
        title: "gRPC 治理与状态感知 (GrpcGovernance)",
        description: "感知 gRPC 5 字节消息帧、自动提取响应 Headers 与 Trailers 中的真实业务状态码并支持错误码映射与超时解析。",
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
/// 超限时单次批量淘汰的 key 数(约 1/8 上限):单次 O(n) 扫描排序的代价
/// 摊还到批量新增的 key 上,持续洪泛下开销收敛为常数。
const EVICT_BATCH: usize = MAX_TRACKED_USERS / 8;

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
    ///
    /// 注意用 get 而非 entry().or_default():is_limited 是纯查询,插入空条目
    /// 会让每个被探测的用户名在表里留下垃圾 key(直到某次超限清理才移除),
    /// 攻击者探测用户名的流量即可撑满跟踪表。
    /// 用户名 key 统一归一化为小写:登录匹配用 `eq_ignore_ascii_case`(auth.rs),
    /// 限流 key 若不归一化,"Admin"/"admin"/"ADMIN" 会落入不同桶,攻击者可对同一
    /// 账号按大小写变体各刷满 30 次阈值,绕过按用户名限流。归一化后与匹配语义一致。
    fn normalized_username(username: &str) -> String {
        username.to_ascii_lowercase()
    }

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
        let username = Self::normalized_username(username);
        let mut map = self.attempts.lock().unwrap();
        if let Some(entries) = map.get_mut(&username) {
            entries.retain(|t| now.duration_since(*t) < self.window);
            entries.len() >= self.max_attempts
        } else {
            false
        }
    }

    /// 记录一次失败尝试(用户名 + IP 双维度)。
    pub(crate) fn record_failure(&self, username: &str, ip: Option<&str>) {
        let now = Instant::now();
        if let Some(ip) = ip {
            self.record_one(&self.ip_attempts, ip, now, self.ip_max_attempts);
        }
        self.record_one(
            &self.attempts,
            &Self::normalized_username(username),
            now,
            self.max_attempts,
        );
    }

    /// 单个维度表:清理过期条目;超跟踪上限时按 LRU 批量淘汰最久未活动的 key,
    /// 保证 key 数恒 ≤ `MAX_TRACKED_USERS`(硬上限)。
    ///
    /// **绝不整表 clear,也不淘汰任意 key**:攻击者刷随机用户名时,若受害账号
    /// 恰在被淘汰者中,其失败计数清零后可被继续爆破。LRU 只淘汰最久未活动的
    /// key——被攻击的账号/受害 IP 持续产生新失败记录、last_access 保持新鲜,
    /// 不会成为淘汰目标;被淘汰的 key 本就长期闲置,其计数过期与否影响可忽略。
    fn record_one(
        &self,
        table: &Mutex<HashMap<String, Vec<Instant>>>,
        key: &str,
        now: Instant,
        keep: usize,
    ) {
        let mut map = table.lock().unwrap();
        // 先清理过期条目(尽力而为,洪泛下可能无果)
        if map.len() > MAX_TRACKED_USERS {
            map.retain(|_, entries| {
                entries.retain(|t| now.duration_since(*t) < self.window);
                !entries.is_empty()
            });
        }
        // 仍超限:批量淘汰最久未活动的 EVICT_BATCH 个 key。
        // 单次 O(n) 扫描 + 排序,摊还到该批次新增的 key 上,持续洪泛下
        // 每请求均摊开销为常数;entries 截断(keep)不再需要——key 数被
        // 硬上限约束后,单 key 条目上限(max_attempts)本身已封顶内存。
        if map.len() > MAX_TRACKED_USERS {
            // 先收集待淘汰 key(owned,批次上限 EVICT_BATCH),释放对 map 的
            // 借用后再移除,避免迭代器与 remove 的可变借用冲突。
            let mut candidates: Vec<(String, Instant)> = map
                .iter()
                .filter_map(|(k, entries)| entries.last().map(|t| (k.clone(), *t)))
                .collect();
            candidates.sort_unstable_by_key(|(_, t)| *t);
            let to_evict: Vec<String> = candidates
                .into_iter()
                .take(EVICT_BATCH)
                .map(|(k, _)| k)
                .collect();
            for k in to_evict {
                map.remove(&k);
            }
        }
        let entries = map.entry(key.to_string()).or_default();
        entries.retain(|t| now.duration_since(*t) < self.window);
        entries.push(now);
        // 单 key 条目保留上限:防止极端情况下单 key 无限增长
        if entries.len() > keep {
            entries.drain(..entries.len() - keep);
        }
    }

    /// 成功登录后清除该用户名的失败记录。
    pub(crate) fn clear(&self, username: &str) {
        let mut map = self.attempts.lock().unwrap();
        map.remove(&Self::normalized_username(username));
    }

    /// 成功登录后清除该 IP 的失败记录:IP 桶只增不减时,共享出口 IP 下任一用户
    /// 累计 20 次失败(如改密期反复输错)会把整个网段锁登录 5 分钟(可用性 DoS 面)。
    pub(crate) fn clear_ip(&self, ip: &str) {
        let mut map = self.ip_attempts.lock().unwrap();
        map.remove(ip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归:随机用户名洪泛不得让跟踪表无界增长(原清理只移除过期条目,
    /// 洪泛下所有条目都在窗口内,key 数持续膨胀直至 OOM)。
    #[test]
    fn test_login_limiter_key_count_bounded_under_flood() {
        let limiter = LoginRateLimiter::new();
        // 洪泛 MAX_TRACKED_USERS * 3 个一次性用户名(未达限流阈值,不触发短路)
        for i in 0..MAX_TRACKED_USERS * 3 {
            limiter.record_failure(&format!("flood-user-{}", i), Some("1.2.3.4"));
        }
        let map = limiter.attempts.lock().unwrap();
        assert!(
            map.len() <= MAX_TRACKED_USERS + 1,
            "洪泛后跟踪表必须收敛于上限附近,实际 {} 个(上限 {})",
            map.len(),
            MAX_TRACKED_USERS
        );
        // 单 key 条目数也被截断到 max_attempts
        assert!(
            map.values()
                .all(|entries| entries.len() <= limiter.max_attempts),
            "单 key 条目不得超过 max_attempts"
        );
    }

    /// 回归:is_limited 是纯查询,不得在表中插入空条目(探测用户名的流量
    /// 不得撑满跟踪表)。
    #[test]
    fn test_is_limited_does_not_insert() {
        let limiter = LoginRateLimiter::new();
        assert!(!limiter.is_limited("probe-user", Some("5.6.7.8")));
        let map = limiter.attempts.lock().unwrap();
        assert!(!map.contains_key("probe-user"), "is_limited 不得插入新 key");
    }

    /// 回归:用户名大小写变体必须共享同一限流桶(登录匹配用 eq_ignore_ascii_case,
    /// 限流 key 若不归一化,"admin"/"Admin"/"ADMIN" 各刷满阈值即可绕过按账号限流)。
    #[test]
    fn test_login_limiter_case_insensitive_key() {
        let limiter = LoginRateLimiter::new();
        // 小写刷满阈值
        for _ in 0..limiter.max_attempts {
            limiter.record_failure("admin", Some("1.2.3.4"));
        }
        // 不同大小写变体必须命中同一桶被限流(IP 换掉以排除 IP 维度干扰)
        assert!(limiter.is_limited("Admin", Some("5.6.7.8")));
        assert!(limiter.is_limited("ADMIN", Some("5.6.7.8")));
        // 跟踪表只应存在归一化后的小写 key(清空前)
        {
            let map = limiter.attempts.lock().unwrap();
            assert!(map.contains_key("admin"));
            assert!(!map.contains_key("Admin") && !map.contains_key("ADMIN"));
        }
        // 成功登录清除同样按归一化 key:任意大小写都能清掉桶
        limiter.clear("ADMIN");
        assert!(!limiter.is_limited("admin", Some("5.6.7.8")));
        {
            let map = limiter.attempts.lock().unwrap();
            assert!(!map.contains_key("admin"), "clear 后桶应被移除");
        }
    }
}
