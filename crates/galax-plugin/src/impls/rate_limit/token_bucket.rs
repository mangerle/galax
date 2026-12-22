//! 无锁 GCRA（Generic Cell Rate Algorithm）令牌桶限流器。
//!
//! # 设计原理（Why）
//! GCRA 在数学上与连续补充令牌桶完全等价：通过单一 `AtomicU64` 存储相对于构造基准时刻的
//! 理论到达时间（TAT, 纳秒偏移），以无锁 CAS 循环完成突发判定与配额扣减：
//! - 彻底消除 `RateLimitMode::Global` 共享单桶在多核高并发下的 `Mutex` 锁竞争与唤醒开销；
//! - 初始 `tat_ns = 0` 天然等价于满桶启动，且拒绝时可直接给出精确到毫秒的 `retry_after_ms`。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use super::limiter::RateLimitDecision;

#[derive(Clone, Copy)]
struct GcraParams {
    /// 单个令牌对应的理论间隔（纳秒，>= 1）。
    emission_interval_ns: u64,
    /// 允许的最大突发时间窗口（`capacity * emission_interval_ns`）。
    burst_tolerance_ns: u64,
}

impl GcraParams {
    fn from_bucket(capacity: u32, refill_per_sec: f64) -> Self {
        let emission_interval_ns = if refill_per_sec.is_finite() && refill_per_sec > 0.0 {
            (1_000_000_000.0 / refill_per_sec).round().max(1.0) as u64
        } else {
            u64::MAX
        };
        let burst_tolerance_ns = emission_interval_ns.saturating_mul(u64::from(capacity));
        Self {
            emission_interval_ns,
            burst_tolerance_ns,
        }
    }
}

/// 无锁令牌桶（GCRA）限流器。
///
/// 模板实例的速率与容量在同一插件代际内保持不变；每 key 实例复制参数并独立保存原子状态。
pub struct TokenBucketLimiter {
    params: GcraParams,
    epoch: Instant,
    /// 理论到达时间（Theoretical Arrival Time），单位为相对 `epoch` 的纳秒偏移。
    tat_ns: AtomicU64,
}

impl TokenBucketLimiter {
    /// 创建一个无锁令牌桶限流器（初始满桶，允许启动期突发）。
    pub fn new(capacity: u32, refill_per_sec: f64) -> Self {
        Self::with_params_at(
            GcraParams::from_bucket(capacity, refill_per_sec),
            Instant::now(),
        )
    }

    fn with_params_at(params: GcraParams, epoch: Instant) -> Self {
        Self {
            params,
            epoch,
            tat_ns: AtomicU64::new(0),
        }
    }
}

impl TokenBucketLimiter {
    pub(super) fn try_acquire(&self) -> RateLimitDecision {
        self.try_acquire_at(Instant::now(), None)
    }

    /// 匀速排队模式下执行无锁 GCRA 时间槽预留。
    ///
    /// 若理论放行时刻距当前不超过 `max_wait_ms`，则原子提交新 `tat` 并返回
    /// `Allowed`（无需等待）或 `Wait { wait_ms }`（交由异步协程等待）；
    /// 超出 `max_wait_ms` 时不消耗未来配额，直接返回 `Denied`。
    pub(super) fn try_acquire_queued(&self, max_wait_ms: u64) -> RateLimitDecision {
        self.try_acquire_at(Instant::now(), Some(max_wait_ms))
    }

    /// 使用显式时刻执行无锁 CAS 配额判定，供热路径注入当前时间与测试使用确定性时钟。
    fn try_acquire_at(&self, now: Instant, max_wait_ms: Option<u64>) -> RateLimitDecision {
        let now_ns = now
            .saturating_duration_since(self.epoch)
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        let interval = self.params.emission_interval_ns;
        let tolerance = self.params.burst_tolerance_ns;
        let max_wait_ns = max_wait_ms.map(|ms| ms.saturating_mul(1_000_000));

        let mut tat = self.tat_ns.load(Ordering::Relaxed);
        loop {
            let new_tat = tat.max(now_ns).saturating_add(interval);
            let allow_at = new_tat.saturating_sub(tolerance);
            let wait_ns = allow_at.saturating_sub(now_ns);
            if wait_ns > 0 {
                let Some(limit_ns) = max_wait_ns else {
                    let retry_after_ms = wait_ns.div_ceil(1_000_000).max(1);
                    return RateLimitDecision::Denied {
                        retry_after_ms: Some(retry_after_ms),
                    };
                };
                if wait_ns > limit_ns {
                    let retry_after_ms = wait_ns.div_ceil(1_000_000).max(1);
                    return RateLimitDecision::Denied {
                        retry_after_ms: Some(retry_after_ms),
                    };
                }
            }
            match self.tat_ns.compare_exchange_weak(
                tat,
                new_tat,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return if wait_ns == 0 {
                        RateLimitDecision::Allowed
                    } else {
                        RateLimitDecision::Wait {
                            wait_ms: wait_ns.div_ceil(1_000_000).max(1),
                        }
                    };
                }
                Err(actual) => tat = actual,
            }
        }
    }

    pub(super) fn new_instance(&self) -> Self {
        TokenBucketLimiter::with_params_at(self.params, Instant::now())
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
        let lb = TokenBucketLimiter::with_params_at(GcraParams::from_bucket(2, 100.0), now); // 100/s => 10ms/令牌
        assert_eq!(lb.try_acquire_at(now, None), RateLimitDecision::Allowed);
        assert_eq!(lb.try_acquire_at(now, None), RateLimitDecision::Allowed);
        assert_eq!(
            lb.try_acquire_at(now, None),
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
        let lb = TokenBucketLimiter::with_params_at(GcraParams::from_bucket(1, 100.0), now); // 10ms/令牌
        assert_eq!(lb.try_acquire_at(now, None), RateLimitDecision::Allowed);
        assert!(matches!(
            lb.try_acquire_at(now, None),
            RateLimitDecision::Denied { .. }
        ));
        let later = now + Duration::from_millis(30);
        assert_eq!(
            lb.try_acquire_at(later, None),
            RateLimitDecision::Allowed,
            "等待超过单个令牌补充周期后应恢复放行"
        );
    }

    #[test]
    fn test_queueing_reserves_staggered_slots_and_rejects_beyond_max_wait() {
        let now = Instant::now();
        // 10 QPS => 100ms/令牌，容量 1 => 第 1 个立即放行，后续依次排队 100ms、200ms
        let lb = TokenBucketLimiter::with_params_at(GcraParams::from_bucket(1, 10.0), now);
        assert_eq!(
            lb.try_acquire_at(now, Some(250)),
            RateLimitDecision::Allowed
        );
        assert_eq!(
            lb.try_acquire_at(now, Some(250)),
            RateLimitDecision::Wait { wait_ms: 100 }
        );
        assert_eq!(
            lb.try_acquire_at(now, Some(250)),
            RateLimitDecision::Wait { wait_ms: 200 }
        );
        // 第 4 个需要等待 300ms > 250ms，必须拒绝且不推进 tat
        assert_eq!(
            lb.try_acquire_at(now, Some(250)),
            RateLimitDecision::Denied {
                retry_after_ms: Some(300)
            }
        );
        assert_eq!(
            lb.try_acquire_at(now, Some(250)),
            RateLimitDecision::Denied {
                retry_after_ms: Some(300)
            },
            "被拒绝的请求不得消耗未来排队时间槽"
        );
    }
}
