use super::state_machine::BreakerRuntimeConfig;
use super::*;
use std::time::{Duration, Instant};

/// 默认阈值:失败率/慢调用率均 50%,滑动窗口 4,最小调用数 4。
fn thresholds() -> BreakerThresholds {
    BreakerThresholds {
        failure_rate_threshold: 0.5,
        slow_call_rate_threshold: 0.5,
        sliding_window_size: 4,
        minimum_number_of_calls: 4,
    }
}

/// 默认运行时:阈值见 [`thresholds`],冷却 15s,慢调用阈值 1000ms,探测超时 1000ms。
fn make_runtime() -> BreakerRuntime {
    BreakerRuntime::new(BreakerRuntimeConfig {
        thresholds: thresholds(),
        wait_duration: Duration::from_secs(15),
        slow_call_duration_ms: 1000,
        probe_timeout: Duration::from_millis(1000),
        half_open_success_threshold: 3,
    })
}

const SLOW_MS: u64 = 2000;
const FAST_MS: u64 = 0;

mod half_open;
mod plugin;
mod state;
