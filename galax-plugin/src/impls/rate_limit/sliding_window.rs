use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::limiter::{RateLimitDecision, RateLimiter};

/// 滑动窗口内部状态。每个 key 一份。
struct SlidingWindowState {
    /// 窗口内已通过请求的时间戳队列(单调递增)。
    timestamps: VecDeque<Instant>,
}

/// 滑动窗口限流器(精确实现)。
///
/// 在 `window` 时间窗口内最多允许 `max_requests` 个请求通过。
/// 每次请求先清理队列中早于 `now - window` 的过期时间戳,再判断队列长度。
///
/// 相比固定窗口算法,滑动窗口不存在窗口边界处的双倍流量突刺;
/// 相比滑动窗口对数器(分桶近似),本实现精确无误差,适合单机中小 QPS 场景。
/// 每次 acquire 的均摊成本为 O(1)(过期清理均摊到每次请求)。
pub struct SlidingWindowLimiter {
    window: Duration,
    max_requests: u32,
    state: Mutex<SlidingWindowState>,
}

impl SlidingWindowLimiter {
    /// 创建一个滑动窗口限流器。
    ///
    /// - `window`:滑动窗口时长。
    /// - `max_requests`:窗口内允许通过的最大请求数。
    pub fn new(window: Duration, max_requests: u32) -> Self {
        Self {
            window,
            max_requests,
            state: Mutex::new(SlidingWindowState {
                timestamps: VecDeque::with_capacity(max_requests.max(1) as usize),
            }),
        }
    }
}

impl RateLimiter for SlidingWindowLimiter {
    fn try_acquire(&self) -> RateLimitDecision {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let cutoff = now - self.window;

        // 1. 清理窗口外的过期时间戳(队首最小,逐个弹出直到队首在窗口内)
        while let Some(front) = state.timestamps.front() {
            if *front <= cutoff {
                state.timestamps.pop_front();
            } else {
                break;
            }
        }

        // 2. 窗口内请求数未满:记录本次时间戳,放行
        if (state.timestamps.len() as u32) < self.max_requests {
            state.timestamps.push_back(now);
            return RateLimitDecision::Allowed;
        }

        // 3. 已满:计算最早请求何时滑出窗口,作为 Retry-After
        let retry_after_ms = state
            .timestamps
            .front()
            .map(|&earliest| {
                let expire_at = earliest + self.window;
                let remaining = expire_at.saturating_duration_since(now);
                remaining.as_millis() as u64
            })
            // 理论上不会 None(队列已满说明非空),兜底给 1ms 避免空 Retry-After
            .or(Some(1));

        RateLimitDecision::Denied { retry_after_ms }
    }

    fn new_instance(&self) -> Arc<dyn RateLimiter> {
        Arc::new(SlidingWindowLimiter::new(self.window, self.max_requests))
    }

    fn algorithm(&self) -> &'static str {
        "sliding_window"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    #[test]
    fn test_allows_up_to_max_within_window() {
        // 窗口内前 max_requests 次应放行
        let lb = SlidingWindowLimiter::new(Duration::from_millis(200), 3);
        for i in 0..3 {
            assert_eq!(
                lb.try_acquire(),
                RateLimitDecision::Allowed,
                "窗口内第 {} 次应放行",
                i + 1
            );
        }
    }

    #[test]
    fn test_denies_beyond_max_within_window() {
        // 超过 max 应拒绝
        let lb = SlidingWindowLimiter::new(Duration::from_millis(200), 2);
        lb.try_acquire();
        lb.try_acquire();
        match lb.try_acquire() {
            RateLimitDecision::Denied { retry_after_ms } => {
                // 最早请求将在 ~200ms 后滑出,容忍调度抖动
                let ms = retry_after_ms.expect("拒绝时应给出 retry_after_ms");
                assert!(ms <= 200, "retry_after_ms 不应超过窗口长度,实际 {}", ms);
            }
            other => panic!("超过 max 应拒绝,实际 {:?}", other),
        }
    }

    #[test]
    fn test_recovers_after_window_slides() {
        // 等待整个窗口滑过后应恢复放行
        let lb = SlidingWindowLimiter::new(Duration::from_millis(80), 1);
        assert_eq!(lb.try_acquire(), RateLimitDecision::Allowed);
        assert!(matches!(lb.try_acquire(), RateLimitDecision::Denied { .. }));
        sleep(Duration::from_millis(100)); // 超过窗口长度
        assert_eq!(
            lb.try_acquire(),
            RateLimitDecision::Allowed,
            "窗口滑过后应恢复放行"
        );
    }

    #[test]
    fn test_expired_timestamps_evicted() {
        // 间歇请求不应累积旧时间戳导致后续被误拒
        let lb = SlidingWindowLimiter::new(Duration::from_millis(50), 2);
        lb.try_acquire();
        sleep(Duration::from_millis(70)); // 首个时间戳过期
        lb.try_acquire();
        // 此时窗口内只有 1 个时间戳,应仍可放行 1 次
        assert_eq!(
            lb.try_acquire(),
            RateLimitDecision::Allowed,
            "过期时间戳应被清理,不应占用配额"
        );
    }
}
