use std::time::Instant;

use parking_lot::Mutex;

use super::limiter::RateLimitDecision;

#[derive(Clone, Copy)]
struct TokenBucketParams {
    capacity: u32,
    refill_per_sec: f64,
}

/// 令牌桶内部状态。每个 key 一份,由插件通过 `new_instance` 克隆出独立实例。
struct TokenBucketState {
    /// 当前令牌数。使用 f64 避免整数补充时的累计下取整误差。
    tokens: f64,
    /// 上次补充令牌的时间戳。
    last_refill: Instant,
}

/// 令牌桶限流器。
///
/// 模板实例的速率与容量在同一插件代际内保持不变；每 key 实例复制参数并独立保存状态。
pub struct TokenBucketLimiter {
    params: TokenBucketParams,
    state: Mutex<TokenBucketState>,
}

impl TokenBucketLimiter {
    /// 创建一个令牌桶限流器。
    pub fn new(capacity: u32, refill_per_sec: f64) -> Self {
        Self::with_params(
            TokenBucketParams {
                capacity,
                refill_per_sec,
            },
            capacity,
        )
    }

    fn with_params(params: TokenBucketParams, initial_tokens: u32) -> Self {
        Self {
            params,
            state: Mutex::new(TokenBucketState {
                tokens: initial_tokens as f64, // 初始满桶,允许启动期突发
                last_refill: Instant::now(),
            }),
        }
    }
}

impl TokenBucketLimiter {
    pub(super) fn try_acquire(&self) -> RateLimitDecision {
        // 在锁外读取单调时钟，缩短互斥锁临界区，避免时钟系统调用放大同 key 串行度。
        self.try_acquire_at(Instant::now())
    }

    /// 使用显式时刻执行配额判定，供热路径注入当前时间与测试使用确定性时钟。
    fn try_acquire_at(&self, now: Instant) -> RateLimitDecision {
        let p = self.params;
        let mut state = self.state.lock();

        // 1. 懒补充:按距上次补充的流逝时间,线性补充令牌,上限不超过最新容量
        let elapsed = now
            .saturating_duration_since(state.last_refill)
            .as_secs_f64();
        state.tokens = (state.tokens + elapsed * p.refill_per_sec).min(p.capacity as f64);
        state.last_refill = now;

        // 2. 令牌充足:扣减 1 个,放行
        if state.tokens >= 1.0 {
            state.tokens -= 1.0;
            return RateLimitDecision::Allowed;
        }

        // 3. 令牌不足:计算还需等待多久才能凑够 1 个令牌,作为 Retry-After
        let need = 1.0 - state.tokens;
        let retry_after_secs = need / p.refill_per_sec;
        let retry_after_ms = (retry_after_secs * 1000.0).ceil() as u64;
        RateLimitDecision::Denied {
            retry_after_ms: Some(retry_after_ms),
        }
    }

    pub(super) fn new_instance(&self) -> Self {
        TokenBucketLimiter::with_params(self.params, self.params.capacity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_initial_full_bucket_allows_burst() {
        // 初始满桶:连续 acquire capacity 次都应放行
        let lb = TokenBucketLimiter::new(3, 100.0);
        for i in 0..3 {
            assert_eq!(
                lb.try_acquire(),
                RateLimitDecision::Allowed,
                "满桶内第 {} 次应放行",
                i + 1
            );
        }
    }

    #[test]
    fn test_bucket_empty_denies_and_hints_retry() {
        // 桶耗尽后应拒绝，且 retry_after_ms 精确等于补充 1 个令牌的理论耗时
        let now = Instant::now();
        let lb = TokenBucketLimiter::new(2, 100.0); // 100/s => 10ms/令牌
        lb.state.lock().last_refill = now;
        assert_eq!(lb.try_acquire_at(now), RateLimitDecision::Allowed);
        assert_eq!(lb.try_acquire_at(now), RateLimitDecision::Allowed);
        assert_eq!(
            lb.try_acquire_at(now),
            RateLimitDecision::Denied {
                retry_after_ms: Some(10)
            },
            "耗尽后应给出 10ms 重试提示，无需真实等待"
        );
    }

    #[test]
    fn test_tokens_refill_after_wait() {
        // 确定性推进注入时刻：等待 30ms 后容量为 1 的桶恢复放行
        let now = Instant::now();
        let lb = TokenBucketLimiter::new(1, 100.0); // 10ms/令牌
        lb.state.lock().last_refill = now;
        assert_eq!(lb.try_acquire_at(now), RateLimitDecision::Allowed);
        assert!(matches!(
            lb.try_acquire_at(now),
            RateLimitDecision::Denied { .. }
        ));
        let later = now + Duration::from_millis(30);
        assert_eq!(
            lb.try_acquire_at(later),
            RateLimitDecision::Allowed,
            "推进时刻后应恢复放行"
        );
        assert!(matches!(
            lb.try_acquire_at(later),
            RateLimitDecision::Denied { .. }
        ));
    }

    #[test]
    fn test_capacity_caps_refill() {
        // 长时间不活动后,令牌不会超过容量上限（注入推进 50ms 理论可补 5 个但仅保留 2 个）
        let now = Instant::now();
        let lb = TokenBucketLimiter::new(2, 100.0);
        lb.state.lock().last_refill = now;
        let later = now + Duration::from_millis(50);
        assert_eq!(lb.try_acquire_at(later), RateLimitDecision::Allowed);
        assert_eq!(lb.try_acquire_at(later), RateLimitDecision::Allowed);
        assert!(matches!(
            lb.try_acquire_at(later),
            RateLimitDecision::Denied { .. }
        ));
    }
}
