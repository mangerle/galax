use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallRecord {
    pub is_failure: bool,
    pub is_slow: bool,
}

/// 熔断器 Closed 状态下的判定阈值集合。
#[derive(Debug, Clone, Copy)]
pub struct BreakerThresholds {
    pub failure_rate_threshold: f64,
    pub slow_call_rate_threshold: f64,
    pub sliding_window_size: usize,
    pub minimum_number_of_calls: usize,
}

pub struct SlidingWindow {
    pub(crate) records: VecDeque<CallRecord>,
    pub(crate) thresholds: BreakerThresholds,
    /// O(1) 增量统计窗口内失败数，消除每次响应在锁内 O(N) 遍历 VecDeque 的开销。
    failure_count: usize,
    /// O(1) 增量统计窗口内慢调用数。
    slow_count: usize,
}

impl SlidingWindow {
    pub fn new(thresholds: BreakerThresholds) -> Self {
        Self {
            records: VecDeque::with_capacity(thresholds.sliding_window_size.min(4096)),
            thresholds,
            failure_count: 0,
            slow_count: 0,
        }
    }

    pub fn record_call(&mut self, is_failure: bool, is_slow: bool) {
        if self.thresholds.sliding_window_size == 0 {
            return;
        }
        if self.records.len() >= self.thresholds.sliding_window_size
            && let Some(evicted) = self.records.pop_front()
        {
            if evicted.is_failure {
                self.failure_count = self.failure_count.saturating_sub(1);
            }
            if evicted.is_slow {
                self.slow_count = self.slow_count.saturating_sub(1);
            }
        }
        if is_failure {
            self.failure_count += 1;
        }
        if is_slow {
            self.slow_count += 1;
        }
        self.records.push_back(CallRecord {
            is_failure,
            is_slow,
        });
    }

    /// 统计窗口内的 (总数, 失败数, 慢调用数)（O(1) 常数时间）。
    #[inline]
    fn counts(&self) -> (usize, usize, usize) {
        (self.records.len(), self.failure_count, self.slow_count)
    }

    /// 判断滑动窗口是否已满且无任何失败/慢调用记录（数学不动点：再记录一次正常快成功状态完全不变）。
    #[inline]
    pub fn is_full_and_clean(&self) -> bool {
        self.records.len() >= self.thresholds.sliding_window_size
            && self.failure_count == 0
            && self.slow_count == 0
    }

    /// 窗口内是否存在任意失败或慢调用记录。
    #[inline]
    pub fn has_errors(&self) -> bool {
        self.failure_count > 0 || self.slow_count > 0
    }

    /// 批量记入无锁快路径累积的正常快成功调用（上界钳位到窗口尺寸，防止无谓循环）。
    pub fn record_clean_batch(&mut self, count: usize) {
        if count == 0 || self.thresholds.sliding_window_size == 0 {
            return;
        }
        let n = count.min(self.thresholds.sliding_window_size);
        if n == self.thresholds.sliding_window_size {
            self.records.clear();
            self.failure_count = 0;
            self.slow_count = 0;
            self.records.resize(
                n,
                CallRecord {
                    is_failure: false,
                    is_slow: false,
                },
            );
            return;
        }
        for _ in 0..n {
            self.record_call(false, false);
        }
    }

    pub fn should_open(&self) -> bool {
        let (total, failures, slow_calls) = self.counts();
        if total >= self.thresholds.minimum_number_of_calls {
            let total = total as f64;
            let fail_rate = failures as f64 / total;
            let slow_rate = slow_calls as f64 / total;
            fail_rate >= self.thresholds.failure_rate_threshold
                || slow_rate >= self.thresholds.slow_call_rate_threshold
        } else {
            false
        }
    }

    pub fn current_rates(&self) -> (f64, f64) {
        let (total, failures, slow_calls) = self.counts();
        if total == 0 {
            return (0.0, 0.0);
        }
        let total = total as f64;
        (failures as f64 / total, slow_calls as f64 / total)
    }

    pub fn clear(&mut self) {
        self.records.clear();
        self.failure_count = 0;
        self.slow_count = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thresholds() -> BreakerThresholds {
        BreakerThresholds {
            failure_rate_threshold: 0.5,
            slow_call_rate_threshold: 0.5,
            sliding_window_size: 4,
            minimum_number_of_calls: 4,
        }
    }

    #[test]
    fn test_record_call_and_eviction() {
        let mut window = SlidingWindow::new(BreakerThresholds {
            sliding_window_size: 2,
            minimum_number_of_calls: 2,
            failure_rate_threshold: 0.5,
            slow_call_rate_threshold: 0.5,
        });
        window.record_call(true, false);
        window.record_call(false, false);
        window.record_call(true, false); // 应该淘汰第 1 个
        assert_eq!(window.records.len(), 2);
        assert!(!window.records.front().unwrap().is_failure);
        assert!(window.records.back().unwrap().is_failure);
    }

    #[test]
    fn test_should_open_thresholds() {
        let mut window = SlidingWindow::new(thresholds());
        // 未达到最小调用数
        window.record_call(true, false);
        assert!(!window.should_open());

        window.record_call(true, false);
        window.record_call(false, false);
        window.record_call(false, false);
        // 达到最小调用数 (4)，失败率 50%
        assert!(window.should_open());
    }

    #[test]
    fn test_double_marked_counts() {
        let mut window = SlidingWindow::new(BreakerThresholds {
            failure_rate_threshold: 0.5,
            slow_call_rate_threshold: 0.9,
            sliding_window_size: 4,
            minimum_number_of_calls: 4,
        });
        window.record_call(true, true);
        window.record_call(true, true);
        window.record_call(false, false);
        window.record_call(false, false);
        // 既失败又慢，应该计入 failure_rate (50% >= 50%)
        assert!(window.should_open());
    }
}
