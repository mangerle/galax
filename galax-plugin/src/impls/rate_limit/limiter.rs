use std::borrow::Cow;
use std::sync::Arc;

use pingora::proxy::Session;
use serde::Deserialize;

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
    ///
    /// 用于为新出现的 key 克隆出独立的计数状态。返回 `Arc` 以便插件在
    /// 释放 entries 锁后仍可安全持有引用进行计数决策
    /// (见 [`RateLimitPlugin`](super::RateLimitPlugin))。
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

impl KeySpec {
    /// 返回 key 维度的可读标签,用于日志。
    pub fn label(&self) -> &'static str {
        match self {
            KeySpec::Ip { .. } => "ip",
            KeySpec::Header { .. } => "header",
        }
    }

    /// 从当前请求中提取限流 key。
    ///
    /// 尽可能返回 `Cow::Borrowed` 直接借用请求头中的字符串，零堆分配；
    /// 仅在必须格式化新字符串（TCP 直连地址）时返回 `Cow::Owned`。
    ///
    /// 提取失败时返回静态占位值（`"unknown"`、`"missing"`），
    /// 保证 key 永不为空，失败请求归并同一桶统一计数，避免空 key 击穿。
    pub fn extract<'s>(&self, session: &'s Session) -> Cow<'s, str> {
        match self {
            KeySpec::Ip {
                trust_x_forwarded_for,
            } => {
                // 仅在显式开启信任时才读取代理头(见枚举文档:默认不信任,防伪造绕过)。
                // 共享实现校验代理头为合法 IP:垃圾 XFF 值(攻击者随机字符串)
                // 此前直接作为限流 key,轮换值即可绕过单桶配额;校验后回落
                // 真实 IP 桶,配额按真实客户端生效。IP 需格式化为字符串作为
                // key(直连路径原本即需 to_string,代理头路径由零分配借用
                // 变为一次分配,换取与 ip_restriction 的口径一致)。
                if let Some(ip) =
                    crate::impls::client_ip::resolve_client_ip(session, *trust_x_forwarded_for)
                {
                    return Cow::Owned(ip.to_string());
                }
                // 直连地址不可用(非 IP 套接字)且无有效代理头:静态占位值,
                // 失败请求归并同一桶统一计数,避免空 key 击穿。
                Cow::Borrowed("unknown")
            }
            KeySpec::Header { name } => session
                .req_header()
                .headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(|s| {
                    // key 长度上限:攻击者可发送 1MB 级唯一 header 值作为 key,
                    // 每条目内存与请求头等量级(10 万条目即百 GB 级,MAX_ENTRIES
                    // 只能约束条数无法约束字节量)。超长值折叠为 64 位哈希,
                    // 长度恒为定值;同值仍同桶,限流语义不变(哈希碰撞仅造成
                    // 两个超长值共桶,概率可忽略)。
                    if s.len() > MAX_KEY_BYTES {
                        use sha2::{Digest, Sha256};
                        let digest = Sha256::digest(s.as_bytes());
                        let mut hex_buf = String::with_capacity(17);
                        hex_buf.push('h');
                        for b in &digest[..8] {
                            use std::fmt::Write;
                            let _ = write!(&mut hex_buf, "{:02x}", b);
                        }
                        Cow::Owned(hex_buf)
                    } else {
                        Cow::Borrowed(s) // 直接借用请求头，零堆分配
                    }
                })
                .unwrap_or(Cow::Borrowed("missing")),
        }
    }
}
