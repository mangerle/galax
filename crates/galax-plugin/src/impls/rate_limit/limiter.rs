use std::borrow::Cow;
use std::fmt::Write;
use std::sync::Arc;

use galax_plugin_schema::rate_limit::CompiledKeySpec;
use pingora::proxy::Session;
use sha2::{Digest, Sha256};

/// 限流 key 的最大长度(字节)。超长 key(如 1MB 级伪造 header 值)折叠为
/// 64 位哈希,防止单条目的内存随请求头等量级膨胀(见 `extract_key`)。
const MAX_KEY_BYTES: usize = 256;

/// 限流决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitDecision {
    /// 允许请求通过
    Allowed,
    /// 拒绝请求,附带建议的客户端重试等待时长(毫秒),用于生成 `Retry-After` 响应头。
    Denied { retry_after_ms: Option<u64> },
}

/// 单 key 限流算法 trait。
///
/// 每个实现维护**单个 key** 的计数状态;多 key 的隔离与生命周期由
/// [`RateLimitPlugin`](super::RateLimitPlugin) 通过 `new_instance` 克隆模板实例管理。
///
/// 设计为同步 trait:单机限流是纯内存操作,无需 async 开销。
/// 未来若引入分布式限流(Redis 等),其算法实现与单机内存算法本质不同
/// (依赖服务端原子脚本),应当独立建模,而非强行复用本 trait。
pub trait RateLimiter: Send + Sync {
    /// 尝试获取一个配额,返回允许或拒绝(含建议重试时长)。
    fn try_acquire(&self) -> RateLimitDecision;

    /// 创建一份配置相同、状态独立(归零)的新限流器实例。
    fn new_instance(&self) -> Arc<dyn RateLimiter>;

    /// 算法名称,用于日志与可观测性,如 `"token_bucket"`、`"sliding_window"`。
    fn algorithm(&self) -> &'static str;
}

/// 从当前请求中提取限流 key（基于预编译 `HeaderName` 与缓存客户端 IP 直接查表）。
pub fn extract_key<'s>(
    spec: &CompiledKeySpec,
    session: &'s Session,
    ctx: &crate::context::PluginCtx,
) -> Cow<'s, str> {
    match spec {
        CompiledKeySpec::Ip {
            trust_x_forwarded_for,
        } => {
            if let Some(ip) =
                crate::impls::client_ip::resolve_client_ip(session, ctx, *trust_x_forwarded_for)
            {
                return Cow::Owned(ip.to_string());
            }
            Cow::Borrowed("unknown")
        }
        CompiledKeySpec::Header { name } => session
            .req_header()
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.len() > MAX_KEY_BYTES {
                    let digest = Sha256::digest(s.as_bytes());
                    let mut hex_buf = String::with_capacity(17);
                    hex_buf.push('h');
                    for b in &digest[..8] {
                        let _ = write!(&mut hex_buf, "{:02x}", b);
                    }
                    Cow::Owned(hex_buf)
                } else {
                    Cow::Borrowed(s)
                }
            })
            .unwrap_or(Cow::Borrowed("missing")),
    }
}
