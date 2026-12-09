use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use parking_lot::Mutex;

use super::AlgorithmSpec;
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

#[derive(Clone, Copy)]
struct SlidingWindowParams {
    max_requests: u32,
    bucket_width_ms: u64,
    effective_buckets: usize,
}

impl SlidingWindowParams {
    fn from_window(window_ms: u64, max_requests: u32) -> Self {
        let bucket_width_ms = 1u64.max(window_ms.div_ceil(NUM_BUCKETS as u64));
        let effective_buckets =
            window_ms.div_ceil(bucket_width_ms).min(NUM_BUCKETS as u64) as usize;
        Self {
            max_requests,
            bucket_width_ms,
            effective_buckets,
        }
    }
}

/// 滑动窗口内部状态。每个 key 一份。
struct SlidingWindowState {
    /// 环形缓冲区存储固定数量的子桶状态
    buckets: [Bucket; NUM_BUCKETS],
    /// 创建或窗口大小变更重置的时间点，用于计算高精度相对毫秒数
    start_time: Instant,
    /// 记录当前桶数组对应的分桶宽度与桶数，热更新仅变更 `max_requests` 时保留全部历史计数
    last_bucket_width_ms: u64,
    last_effective_buckets: usize,
}

/// 滑动窗口限流器(分桶高效实现，共享热更新参数句柄)。
pub struct SlidingWindowLimiter {
    params: Arc<ArcSwap<SlidingWindowParams>>,
    state: Mutex<SlidingWindowState>,
}

impl SlidingWindowLimiter {
    /// 创建一个分桶滑动窗口限流器。
    pub fn new(window: Duration, max_requests: u32) -> Self {
        let params = SlidingWindowParams::from_window(window.as_millis() as u64, max_requests);
        Self::with_shared_params(Arc::new(ArcSwap::from_pointee(params)), params)
    }

    fn with_shared_params(
        params: Arc<ArcSwap<SlidingWindowParams>>,
        init: SlidingWindowParams,
    ) -> Self {
        Self {
            params,
            state: Mutex::new(SlidingWindowState {
                buckets: [Bucket::default(); NUM_BUCKETS],
                start_time: Instant::now(),
                last_bucket_width_ms: init.bucket_width_ms,
                last_effective_buckets: init.effective_buckets,
            }),
        }
    }
}

impl RateLimiter for SlidingWindowLimiter {
    fn try_acquire(&self) -> RateLimitDecision {
        let p = self.params.load();
        let mut state = self.state.lock();
        let now = Instant::now();
        if state.last_bucket_width_ms != p.bucket_width_ms
            || state.last_effective_buckets != p.effective_buckets
        {
            state.buckets = [Bucket::default(); NUM_BUCKETS];
            state.start_time = now;
            state.last_bucket_width_ms = p.bucket_width_ms;
            state.last_effective_buckets = p.effective_buckets;
        }
        let elapsed_ms = now.saturating_duration_since(state.start_time).as_millis() as u64;

        // 计算当前请求落在哪个全局子桶 ID 上
        let current_bucket_id = elapsed_ms / p.bucket_width_ms;
        // 当前有效滑动窗口内的最小子桶 ID(按实际生效桶数计算)
        let min_valid_bucket_id = current_bucket_id.saturating_sub(p.effective_buckets as u64 - 1);

        // 1. 统计当前有效窗口内所有有效子桶的请求总数
        let mut current_total: u64 = 0;
        for b in &state.buckets {
            if b.bucket_id >= min_valid_bucket_id {
                current_total += b.count;
            }
        }

        // 2. 窗口内请求数未满: 累加当前子桶计数并放行
        if current_total < p.max_requests as u64 {
            let idx = (current_bucket_id as usize) % p.effective_buckets;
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
                let expire_ms = (id + p.effective_buckets as u64) * p.bucket_width_ms;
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
        let cur = *self.params.load_full();
        Arc::new(SlidingWindowLimiter::with_shared_params(
            self.params.clone(),
            cur,
        ))
    }

    fn reconfigure(&self, spec: &AlgorithmSpec) -> bool {
        let AlgorithmSpec::SlidingWindow {
            window_ms,
            max_requests,
        } = spec
        else {
            return false;
        };
        let next = SlidingWindowParams::from_window(*window_ms, *max_requests);
        self.params.store(Arc::new(next));
        true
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
                let params = lb.params.load();
                let actual_window = params.effective_buckets as u64 * params.bucket_width_ms;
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
