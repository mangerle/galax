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

    pub fn should_open(&self) -> bool {
        if self.records.len() >= self.thresholds.minimum_number_of_calls {
            let total = self.records.len() as f64;
            let failures = self.records.iter().filter(|r| r.is_failure).count() as f64;
            let slow_calls = self.records.iter().filter(|r| r.is_slow).count() as f64;

            let fail_rate = failures / total;
            let slow_rate = slow_calls / total;

            fail_rate >= self.thresholds.failure_rate_threshold
                || slow_rate >= self.thresholds.slow_call_rate_threshold
        } else {
            false
        }
    }

    pub fn current_rates(&self) -> (f64, f64) {
        if self.records.is_empty() {
            return (0.0, 0.0);
        }
        let total = self.records.len() as f64;
        let failures = self.records.iter().filter(|r| r.is_failure).count() as f64;
        let slow_calls = self.records.iter().filter(|r| r.is_slow).count() as f64;
        (failures / total, slow_calls / total)
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }
}
