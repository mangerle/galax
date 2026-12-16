use std::borrow::Cow;
use std::fmt::Write;

use http::header::HeaderName;
use pingora::proxy::Session;
use sha2::{Digest, Sha256};

use super::sliding_window::SlidingWindowLimiter;
use super::token_bucket::TokenBucketLimiter;

/// 限流 key 的最大长度(字节)。超长 key(如 1MB 级伪造 header 值)折叠为
/// 64 位哈希,防止单条目的内存随请求头等量级膨胀。
const MAX_KEY_BYTES: usize = 256;

/// 限流决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimitDecision {
    /// 允许请求通过
    Allowed,
    /// 拒绝请求,附带建议的客户端重试等待时长(毫秒),用于生成 `Retry-After` 响应头。
    Denied { retry_after_ms: Option<u64> },
}

/// 单机限流算法闭集枚举。
///
/// # 设计原理（Why）
/// 单机内存限流算法为已知闭集（令牌桶与滑动窗口）；采用静态枚举替代 `Arc<dyn RateLimiter>`
/// 可彻底消除热路径的虚表间接调用与 `Global` 模式的额外堆分配，同时保持新实例派生零装箱。
pub(super) enum Limiter {
    TokenBucket(TokenBucketLimiter),
    /// 滑动窗口内含定长子桶数组（~320B），装箱避免拉大令牌桶变体体积。
    SlidingWindow(Box<SlidingWindowLimiter>),
}

impl Limiter {
    /// 尝试获取一个配额，返回允许或拒绝（含建议重试时长）。
    #[inline]
    pub(super) fn try_acquire(&self) -> RateLimitDecision {
        match self {
            Self::TokenBucket(limiter) => limiter.try_acquire(),
            Self::SlidingWindow(limiter) => limiter.try_acquire(),
        }
    }

    /// 创建一份配置相同、状态归零的新限流器实例。
    #[inline]
    pub(super) fn new_instance(&self) -> Self {
        match self {
            Self::TokenBucket(limiter) => Self::TokenBucket(limiter.new_instance()),
            Self::SlidingWindow(limiter) => Self::SlidingWindow(Box::new(limiter.new_instance())),
        }
    }

    /// 算法名称，用于日志与可观测性。
    #[inline]
    pub(super) fn algorithm(&self) -> &'static str {
        match self {
            Self::TokenBucket(_) => "token_bucket",
            Self::SlidingWindow(_) => "sliding_window",
        }
    }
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
        .unwrap_or(Cow::Borrowed("missing"))
}
