use std::borrow::Cow;
use std::fmt::Write;

use http::header::HeaderName;
use pingora::proxy::Session;
use sha2::{Digest, Sha256};

use super::sliding_window::SlidingWindowLimiter;
use super::token_bucket::TokenBucketLimiter;
use super::warm_up::WarmUpTokenBucketLimiter;

/// 限流 key 的最大长度(字节)。超长 key(如 1MB 级伪造 header 值)折叠为
/// 64 位哈希,防止单条目的内存随请求头等量级膨胀。
const MAX_KEY_BYTES: usize = 256;

/// 限流决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitDecision {
    /// 允许请求立即通过。
    Allowed,
    /// 匀速排队模式下已预留未来发包槽位，须异步等待指定毫秒后放行。
    Wait { wait_ms: u64 },
    /// 拒绝请求,附带建议的客户端重试等待时长(毫秒),用于生成 `Retry-After` 响应头。
    Denied { retry_after_ms: Option<u64> },
}

/// 单机限流算法闭集枚举。
///
/// # 设计原理（Why）
/// 单机内存限流算法为已知闭集（令牌桶、冷启动预热令牌桶与滑动窗口）；采用静态枚举替代
/// `Arc<dyn RateLimiter>` 可彻底消除热路径的虚表间接调用与 `Global` 模式的额外堆分配。
pub(super) enum Limiter {
    TokenBucket(TokenBucketLimiter),
    /// 预热令牌桶包含互斥状态，装箱以保持 `TokenBucket` 变体紧凑。
    WarmUp(Box<WarmUpTokenBucketLimiter>),
    /// 滑动窗口内含定长子桶数组（~320B），装箱避免拉大令牌桶变体体积。
    SlidingWindow(Box<SlidingWindowLimiter>),
}

impl Limiter {
    /// 尝试获取一个配额，返回允许或拒绝（含建议重试时长）。
    #[inline]
    pub(super) fn try_acquire(&self) -> RateLimitDecision {
        match self {
            Self::TokenBucket(limiter) => limiter.try_acquire(),
            Self::WarmUp(limiter) => limiter.try_acquire(),
            Self::SlidingWindow(limiter) => limiter.try_acquire(),
        }
    }

    /// 匀速排队模式下预留未来发包时间槽；非令牌桶变体自动退回即时判定。
    #[inline]
    pub(super) fn try_acquire_queued(&self, max_wait_ms: u64) -> RateLimitDecision {
        match self {
            Self::TokenBucket(limiter) => limiter.try_acquire_queued(max_wait_ms),
            Self::WarmUp(limiter) => limiter.try_acquire(),
            Self::SlidingWindow(limiter) => limiter.try_acquire(),
        }
    }

    /// 创建一份配置相同、状态归零的新限流器实例。
    #[inline]
    pub(super) fn new_instance(&self) -> Self {
        match self {
            Self::TokenBucket(limiter) => Self::TokenBucket(limiter.new_instance()),
            Self::WarmUp(limiter) => Self::WarmUp(Box::new(limiter.new_instance())),
            Self::SlidingWindow(limiter) => Self::SlidingWindow(Box::new(limiter.new_instance())),
        }
    }

    /// 算法名称，用于日志与可观测性。
    #[inline]
    pub(super) fn algorithm(&self) -> &'static str {
        match self {
            Self::TokenBucket(_) => "token_bucket",
            Self::WarmUp(_) => "token_bucket_warm_up",
            Self::SlidingWindow(_) => "sliding_window",
        }
    }
}

/// 将超长限流 Key 折叠为固定长度 SHA-256 前缀哈希（统一复用于 Header 与 Expr 维度，防止内存与 Redis 键膨胀）。
pub(super) fn fold_long_key<'s>(raw: &'s str) -> Cow<'s, str> {
    if raw.len() <= MAX_KEY_BYTES {
        return Cow::Borrowed(raw);
    }
    let digest = Sha256::digest(raw.as_bytes());
    let mut hex_buf = String::with_capacity(17);
    hex_buf.push('h');
    for b in &digest[..8] {
        let _ = write!(&mut hex_buf, "{:02x}", b);
    }
    Cow::Owned(hex_buf)
}

/// 从指定请求头提取限流 key，超长值折叠为固定长度哈希防止内存膨胀。
pub(super) fn extract_header_key<'s>(name: &HeaderName, session: &'s Session) -> Cow<'s, str> {
    session
        .req_header()
        .headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fold_long_key)
        .unwrap_or(Cow::Borrowed("missing"))
}
