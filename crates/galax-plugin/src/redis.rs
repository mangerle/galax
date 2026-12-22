//! 分布式 Redis 协同能力抽象契约（解耦 `galax-plugin` 与具体 Redis 驱动）。
//!
//! # 设计原理（Why）
//! - 限流、OIDC 有状态会话与后续 WAF 动态封禁均依赖同一组原子/KV 原语；
//! - 将契约收敛为轻量异步 trait [`RedisService`]（类比 [`crate::ServiceEndpointResolver`]），
//!   使 `galax-plugin` 不直接依赖重型 Redis 驱动 `fred`，同时允许单元测试通过纯内存 Mock
//!   完整覆盖超时、降级、集群脚本回退与会话过期分支。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use thiserror::Error;

/// 插件层 Redis 异步操作 boxed Future 类型。
pub type RedisFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, RedisError>> + Send + 'a>>;

/// 分布式 Redis 操作统一错误枚举。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum RedisError {
    /// Redis 连接池未就绪或尚未完成初始化。
    #[error("Redis 服务未就绪: {reason}")]
    Unavailable { reason: String },
    /// 单次命令超过调用方指定超时上限。
    #[error("Redis 操作超时 [op={op}, timeout_ms={timeout_ms}]")]
    Timeout { op: &'static str, timeout_ms: u64 },
    /// 服务端或网络传输异常。
    #[error("Redis 操作失败 [op={op}]: {reason}")]
    Command { op: &'static str, reason: String },
}

/// 原子 Lua 限流脚本执行结果（强类型枚举，杜绝 `retry_after_ms` 语义过载）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisRateLimitReply {
    /// 立即放行，附带当前剩余可用额度。
    Allowed { remaining: u64 },
    /// 匀速排队模式下已预留未来发包槽位，须在网关侧异步等待 `wait_ms` 毫秒后放行。
    Wait { wait_ms: u64, remaining: u64 },
    /// 拒绝本次请求，附带建议客户端重试等待时长（毫秒）。
    Denied { retry_after_ms: u64, remaining: u64 },
}

impl RedisRateLimitReply {
    /// 从 Lua 脚本返回的 `[allowed, delay_ms, remaining]` 三元组构造强类型结果。
    pub fn from_lua_triple(allowed: i64, delay_ms: i64, remaining: i64) -> Self {
        let delay = delay_ms.max(0) as u64;
        let rem = remaining.max(0) as u64;
        if allowed == 0 {
            Self::Denied {
                retry_after_ms: delay,
                remaining: rem,
            }
        } else if delay > 0 {
            Self::Wait {
                wait_ms: delay,
                remaining: rem,
            }
        } else {
            Self::Allowed { remaining: rem }
        }
    }
}

/// 分布式限流 Lua 脚本规格（由插件定义、由核心驱动执行 `EVALSHA` + `NOSCRIPT` 回退）。
#[derive(Debug, Clone, Copy)]
pub struct RedisScript<'a> {
    /// 预计算的 Lua 脚本 SHA-1 十六进制摘要（避免每次热路径传输脚本正文）。
    pub sha1: &'a str,
    /// Lua 脚本全文（仅在首次或服务端 `NOSCRIPT` 时回退发送）。
    pub source: &'a str,
}

/// 网关插件共享的 Redis 分布式后端抽象。
pub trait RedisService: Send + Sync {
    /// 返回全局键空间前缀（如 `"galax:"`），调用方与实现方协同保证多环境隔离。
    fn key_prefix(&self) -> &str;

    /// 实时探测当前 Redis 连接池是否存在至少一条已连接会话。
    fn is_connected(&self) -> bool;

    /// 读取指定键的字符串值（自动拼接键空间前缀）；键不存在时返回 `Ok(None)`。
    fn get<'a>(&'a self, key: &'a str, timeout: Duration) -> RedisFuture<'a, Option<String>>;

    /// 写入带 TTL 过期的字符串值（自动拼接键空间前缀）。
    fn set_ex<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        ttl: Duration,
        timeout: Duration,
    ) -> RedisFuture<'a, ()>;

    /// 删除指定键（自动拼接键空间前缀），返回是否实际删除。
    fn del<'a>(&'a self, key: &'a str, timeout: Duration) -> RedisFuture<'a, bool>;

    /// 以 `EVALSHA` 优先、`NOSCRIPT` 自动回退 `EVAL` 的方式执行原子限流 Lua 脚本。
    fn eval_rate_limit<'a>(
        &'a self,
        script: RedisScript<'a>,
        key: &'a str,
        args: &'a [i64],
        timeout: Duration,
    ) -> RedisFuture<'a, RedisRateLimitReply>;

    /// 执行返回整数数组的单键原子 Lua 脚本（`EVALSHA` 优先，`NOSCRIPT` 自动回退 `EVAL`）。
    ///
    /// 供 WAF 动态封禁等需要自定义整数返回协议的插件复用同一套脚本执行与超时契约。
    fn eval_i64_script<'a>(
        &'a self,
        script: RedisScript<'a>,
        key: &'a str,
        args: &'a [i64],
        timeout: Duration,
    ) -> RedisFuture<'a, Vec<i64>>;
}
