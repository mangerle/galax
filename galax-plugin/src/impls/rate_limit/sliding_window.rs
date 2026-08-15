use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use super::limiter::{RateLimitDecision, RateLimiter};

/// 分桶数量。
///
/// 将滑动窗口平均划分为 16 个子桶。选用 16 既能保证精细度（窗口 1/16 粒度），
/// 又能将内存固定在约 200 字节以内（16 * 16 字节），且锁持有时长降低至约 10 纳秒级别。
const NUM_BUCKETS: usize = 16;

/// 单个子桶信息。
#[derive(Debug, Clone, Copy, Default)]
struct Bucket {
    /// 该桶对应的时间槽 ID（全局递增的第几个子桶）
    bucket_id: u64,
    /// 该子桶内放行的请求数。u64:u32 在大窗口(天级)+ 高 QPS 单 key 下可溢出
    /// ——debug 构建 panic 请求线程,release 构建回绕为 0,桶计数清零导致限流
    /// 短暂超放行(绕过)。
    count: u64,
}

/// 滑动窗口内部状态。每个 key 一份。
struct SlidingWindowState {
    /// 环形缓冲区存储固定数量的子桶状态
    buckets: [Bucket; NUM_BUCKETS],
    /// 创建时间点，用于计算高精度相对毫秒数
    start_time: Instant,
}

/// 滑动窗口限流器(分桶高效实现)。
///
/// 在 `window` 时间窗口内最多允许 `max_requests` 个请求通过。
/// 采用分桶滑动窗口算法（Sliding Window Counter）：
/// - 将窗口划分为固定数量的子桶，仅记录每个子桶内的计数值；
/// - 内存占用固定为约 200 字节（彻底解决大流量下 VecDeque 引起的内存暴涨与动态分配）；
/// - 锁内部仅为固定长度数组的纯内存迭代计算（消除复杂清理逻辑，极大缩短持锁时间，解决锁争用）；
/// - 无被动大批量过期清理产生的延迟脉冲。
pub struct SlidingWindowLimiter {
    window: Duration,
    max_requests: u32,
    bucket_width_ms: u64,
    /// 实际生效的子桶数:窗口不足 `NUM_BUCKETS` ms 时按 1ms 粒度缩小桶数,
    /// 避免 5ms 窗口被 16 个 1ms 桶放大成 16ms(3 倍以上偏差)。
    effective_buckets: usize,
    state: Mutex<SlidingWindowState>,
}

impl SlidingWindowLimiter {
    /// 创建一个分桶滑动窗口限流器。
    ///
    /// - `window`:滑动窗口时长。
    /// - `max_requests`:窗口内允许通过的最大请求数。
    pub fn new(window: Duration, max_requests: u32) -> Self {
        let window_ms = window.as_millis() as u64;
        // 桶宽与桶数都用 ceil 除法:窗口不足 16ms 时按 1ms 粒度分桶(有效桶数=毫秒数),
        // 16-31ms 区间桶宽 2ms(ceil(31/16)=2),实际窗口 = effective*bucket ≥ 配置值,
        // 不再被静默缩短为 16ms(旧实现 floor 除法在 16-31ms 区间偏差最高 ~48%)。
        let bucket_width_ms = 1u64.max(window_ms.div_ceil(NUM_BUCKETS as u64));
        let effective_buckets =
            window_ms.div_ceil(bucket_width_ms).min(NUM_BUCKETS as u64) as usize;

        Self {
            window,
            max_requests,
            bucket_width_ms,
            effective_buckets,
            state: Mutex::new(SlidingWindowState {
                buckets: [Bucket::default(); NUM_BUCKETS],
                start_time: Instant::now(),
            }),
        }
    }
}

impl RateLimiter for SlidingWindowLimiter {
    fn try_acquire(&self) -> RateLimitDecision {
        let mut state = self.state.lock();
        let now = Instant::now();
        let elapsed_ms = now.saturating_duration_since(state.start_time).as_millis() as u64;

        // 计算当前请求落在哪个全局子桶 ID 上
        let current_bucket_id = elapsed_ms / self.bucket_width_ms;
        // 当前有效滑动窗口内的最小子桶 ID(按实际生效桶数计算)
        let min_valid_bucket_id =
            current_bucket_id.saturating_sub(self.effective_buckets as u64 - 1);

        // 1. 统计当前有效窗口内所有有效子桶的请求总数
        let mut current_total: u64 = 0;
        for b in &state.buckets {
            if b.bucket_id >= min_valid_bucket_id {
                current_total += b.count;
            }
        }

        // 2. 窗口内请求数未满: 累加当前子桶计数并放行
        if current_total < self.max_requests as u64 {
            let idx = (current_bucket_id as usize) % self.effective_buckets;
            if state.buckets[idx].bucket_id == current_bucket_id {
                state.buckets[idx].count += 1;
            } else {
                state.buckets[idx] = Bucket {
                    bucket_id: current_bucket_id,
                    count: 1,
                };
            }
            return RateLimitDecision::Allowed;
        }

        // 3. 已满: 找到最早的有效非空子桶，计算其彻底滑出窗口的时间作为 Retry-After
        let earliest_bucket_id = state
            .buckets
            .iter()
            .filter(|b| b.bucket_id >= min_valid_bucket_id && b.count > 0)
            .map(|b| b.bucket_id)
            .min();

        let retry_after_ms = match earliest_bucket_id {
            Some(id) => {
                // 最早桶完全滑出窗口的时间槽为 id + 有效桶数
                let expire_ms = (id + self.effective_buckets as u64) * self.bucket_width_ms;
                let remaining = expire_ms.saturating_sub(elapsed_ms);
                remaining.max(1)
            }
            None => 1,
        };

        RateLimitDecision::Denied {
            retry_after_ms: Some(retry_after_ms),
        }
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
                // 最早请求将在窗口后滑出,容忍调度抖动;
                // ceil 分桶下实际窗口 = effective_buckets × bucket_width(可能略大于配置)
                let ms = retry_after_ms.expect("拒绝时应给出 retry_after_ms");
                let actual_window = lb.effective_buckets as u64 * lb.bucket_width_ms;
                assert!(
                    ms <= actual_window,
                    "retry_after_ms 不应超过实际窗口 {},实际 {}",
                    actual_window,
                    ms
                );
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
