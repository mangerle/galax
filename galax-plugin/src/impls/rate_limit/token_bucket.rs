use std::sync::Arc;
use std::time::Instant;

use arc_swap::ArcSwap;
use parking_lot::Mutex;

use super::AlgorithmSpec;
use super::limiter::{RateLimitDecision, RateLimiter};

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
/// 通过共享 `Arc<ArcSwap<TokenBucketParams>>` 保存速率与容量，热更新时 O(1) 原子替换，
/// 所有已存在活跃 key 在保留当前剩余令牌的前提下立即按新阈值限流。
pub struct TokenBucketLimiter {
    params: Arc<ArcSwap<TokenBucketParams>>,
    state: Mutex<TokenBucketState>,
}

impl TokenBucketLimiter {
    /// 创建一个令牌桶限流器。
    pub fn new(capacity: u32, refill_per_sec: f64) -> Self {
        Self::with_shared_params(
            Arc::new(ArcSwap::from_pointee(TokenBucketParams {
                capacity,
                refill_per_sec,
            })),
            capacity,
        )
    }

    fn with_shared_params(params: Arc<ArcSwap<TokenBucketParams>>, initial_tokens: u32) -> Self {
        Self {
            params,
            state: Mutex::new(TokenBucketState {
                tokens: initial_tokens as f64, // 初始满桶,允许启动期突发
                last_refill: Instant::now(),
            }),
        }
    }
}

impl RateLimiter for TokenBucketLimiter {
    fn try_acquire(&self) -> RateLimitDecision {
        let p = self.params.load();
        let mut state = self.state.lock();
        let now = Instant::now();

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

    fn new_instance(&self) -> Arc<dyn RateLimiter> {
        let cap = self.params.load().capacity;
        Arc::new(TokenBucketLimiter::with_shared_params(
            self.params.clone(),
            cap,
        ))
    }

    fn reconfigure(&self, spec: &AlgorithmSpec) -> bool {
        let AlgorithmSpec::TokenBucket {
            capacity,
            refill_rate,
        } = spec
        else {
            return false;
        };
        self.params.store(Arc::new(TokenBucketParams {
            capacity: *capacity,
            refill_per_sec: *refill_rate as f64,
        }));
        true
    }

    fn algorithm(&self) -> &'static str {
        "token_bucket"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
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
        // 桶耗尽后应拒绝,且 retry_after_ms 合理(约等于补充 1 个令牌的时间)
        let lb = TokenBucketLimiter::new(2, 100.0); // 100/s => 10ms/令牌
        lb.try_acquire();
        lb.try_acquire();
        match lb.try_acquire() {
            RateLimitDecision::Denied { retry_after_ms } => {
                let ms = retry_after_ms.expect("耗尽时应给出 retry_after_ms");
                // 理论 10ms,容忍 [1, 50] 的调度抖动
                assert!(
                    (1..=50).contains(&ms),
                    "retry_after_ms 应在合理区间,实际 {}",
                    ms
                );
            }
            other => panic!("耗尽后应拒绝,实际 {:?}", other),
        }
    }

    #[test]
    fn test_tokens_refill_after_wait() {
        // 等待补充后,被耗尽的桶应恢复放行能力
        let lb = TokenBucketLimiter::new(1, 100.0); // 10ms/令牌
        assert_eq!(lb.try_acquire(), RateLimitDecision::Allowed);
        assert!(matches!(lb.try_acquire(), RateLimitDecision::Denied { .. }));
        sleep(Duration::from_millis(30)); // 足够补充 2+ 个,但受容量 1 上限
        assert_eq!(
            lb.try_acquire(),
            RateLimitDecision::Allowed,
            "等待补充后应恢复放行"
        );
    }

    #[test]
    fn test_capacity_caps_refill() {
        // 长时间不活动后,令牌不会超过容量上限
        let lb = TokenBucketLimiter::new(2, 100.0);
        sleep(Duration::from_millis(50)); // 理论可补充 5 个
        // 但容量上限 2,只能放行 2 次
        assert_eq!(lb.try_acquire(), RateLimitDecision::Allowed);
        assert_eq!(lb.try_acquire(), RateLimitDecision::Allowed);
        assert!(matches!(lb.try_acquire(), RateLimitDecision::Denied { .. }));
    }
}
