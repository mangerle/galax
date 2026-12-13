use std::borrow::Cow;
use std::fmt::Write;
use std::str::FromStr;
use std::sync::Arc;

use http::header::HeaderName;
use pingora::proxy::Session;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// 限流 key 的最大长度(字节)。超长 key(如 1MB 级伪造 header 值)折叠为
/// 64 位哈希,防止单条目的内存随请求头等量级膨胀(见 `KeySpec::extract`)。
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

/// 限流 key 维度规格。决定「按什么维度区分请求方,分别计数」。
///
/// 采用枚举而非 trait object:key 提取逻辑轻量,枚举零开销且配置序列化自然。
///
/// **「作用范围」(本路由 / 整个网关)不由 key 表达**,而由插件挂载位置
/// (全局插件 / 路由插件)决定,二者正交。若要「所有命中本插件的请求共用一个桶」
/// (即路由总量或网关总量限流),将 [`RateLimitConfig`](super::RateLimitConfig)
/// 的 `key` 留空(默认 `None`)即可,无需也无法通过本枚举表达。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "type")]
pub enum KeySpec {
    /// 按客户端 IP 限流。
    ///
    /// 默认使用 TCP 直连地址(不可伪造);仅当网关明确部署在可信反向代理之后,
    /// 且 `trust_x_forwarded_for: true` 时,才优先读取 `X-Forwarded-For` 首个 IP
    /// 与 `X-Real-IP`——否则客户端可伪造这些头直接绕过限流,并对每个伪 IP 各取
    /// 一个满桶,限流形同虚设。
    Ip {
        /// 是否信任 `X-Forwarded-For` / `X-Real-IP` 代理头(默认 false)。
        #[serde(default)]
        trust_x_forwarded_for: bool,
    },
    /// 按指定请求头的值限流(如 `X-User-Id`)。
    Header {
        /// 请求头名称
        name: String,
    },
}

/// 构建期预编译后的限流 Key 提取规格，消除热路径 `HeaderName` 字符串查找与校验开销。
#[derive(Debug, Clone)]
pub enum CompiledKeySpec {
    Ip { trust_x_forwarded_for: bool },
    Header { name: HeaderName },
}

impl KeySpec {
    /// 校验配置期 Key 规格并在构造期预编译 HTTP 请求头名。
    pub fn compile(&self) -> anyhow::Result<CompiledKeySpec> {
        match self {
            KeySpec::Ip {
                trust_x_forwarded_for,
            } => Ok(CompiledKeySpec::Ip {
                trust_x_forwarded_for: *trust_x_forwarded_for,
            }),
            KeySpec::Header { name } => {
                let header_name = HeaderName::from_str(name).map_err(|e| {
                    anyhow::anyhow!(
                        "限流 key.header.name [{}] 不是合法的 HTTP 头名: {}",
                        name,
                        e
                    )
                })?;
                Ok(CompiledKeySpec::Header { name: header_name })
            }
        }
    }
}

impl CompiledKeySpec {
    /// 返回 key 维度的可读标签,用于日志。
    pub fn label(&self) -> &'static str {
        match self {
            CompiledKeySpec::Ip { .. } => "ip",
            CompiledKeySpec::Header { .. } => "header",
        }
    }

    /// 从当前请求中提取限流 key（基于预编译 `HeaderName` 直接查表）。
    pub fn extract<'s>(&self, session: &'s Session) -> Cow<'s, str> {
        match self {
            CompiledKeySpec::Ip {
                trust_x_forwarded_for,
            } => {
                if let Some(ip) =
                    crate::impls::client_ip::resolve_client_ip(session, *trust_x_forwarded_for)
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
}
