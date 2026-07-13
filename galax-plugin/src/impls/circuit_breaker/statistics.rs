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
}

impl SlidingWindow {
    pub fn new(thresholds: BreakerThresholds) -> Self {
        Self {
            records: VecDeque::new(),
            thresholds,
        }
    }

    pub fn record_call(&mut self, is_failure: bool, is_slow: bool) {
        self.records.push_back(CallRecord {
            is_failure,
            is_slow,
        });
        if self.records.len() > self.thresholds.sliding_window_size {
            self.records.pop_front();
        }
    }

    /// 统计窗口内的 (总数, 失败数, 慢调用数)。
    fn counts(&self) -> (usize, usize, usize) {
        let total = self.records.len();
        let failures = self.records.iter().filter(|r| r.is_failure).count();
        let slow_calls = self.records.iter().filter(|r| r.is_slow).count();
        (total, failures, slow_calls)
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
