//! 统一的重试退避与随机抖动辅助。
//!
//! # 设计原理（Why）
//! 快照装饰器重试与 etcd Watch 重连共享同一套指数退避封顶与错峰抖动算法，
//! 避免各模块重复实现不同的倍增/封顶/随机逻辑导致重连风暴或行为不一致。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 轻量确定性伪随机抖动源（LCG）。
#[derive(Debug, Clone)]
pub struct Jitter {
    state: u64,
}

impl Jitter {
    /// 使用当前时间与进程号构造抖动源，使多实例重试自然错峰。
    pub fn from_entropy() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let seed = nanos ^ (u64::from(std::process::id()) << 32) ^ 1;
        Self { state: seed }
    }

    /// 返回 `[0, max_ms)` 范围内的伪随机毫秒数；`max_ms == 0` 时返回 0。
    pub fn next_ms(&mut self, max_ms: u64) -> u64 {
        if max_ms == 0 {
            return 0;
        }
        self.state = self
            .state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.state >> 32) % max_ms
    }
}

/// 指数退避重试器：等待时长从 `min` 起倍增并封顶 `max`，可选叠加随机抖动。
#[derive(Debug, Clone)]
pub struct RetryBackoff {
    min: Duration,
    max: Duration,
    next_base: Duration,
    jitter_max_ms: u64,
    jitter: Jitter,
}

impl RetryBackoff {
    /// 构造退避器；`max` 小于 `min` 时按 `min` 处理。
    pub fn new(min: Duration, max: Duration, jitter_max_ms: u64) -> Self {
        Self {
            min,
            max: max.max(min),
            next_base: min,
            jitter_max_ms,
            jitter: Jitter::from_entropy(),
        }
    }

    /// 返回本次重试等待时长（当前档位 + 抖动），并推进下一档指数退避。
    pub fn next_delay(&mut self) -> Duration {
        let base = self.next_base;
        self.next_base = (self.next_base * 2).min(self.max);
        base + Duration::from_millis(self.jitter.next_ms(self.jitter_max_ms))
    }

    /// 重置回最小退避档位（连接恢复稳定或重试成功后调用）。
    pub fn reset(&mut self) {
        self.next_base = self.min;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_backoff_grows_caps_and_resets() {
        let mut backoff =
            RetryBackoff::new(Duration::from_millis(100), Duration::from_millis(500), 20);
        let first = backoff.next_delay();
        assert!(first >= Duration::from_millis(100) && first < Duration::from_millis(120));
        let second = backoff.next_delay();
        assert!(second >= Duration::from_millis(200) && second < Duration::from_millis(220));
        for _ in 0..5 {
            let _ = backoff.next_delay();
        }
        let capped = backoff.next_delay();
        assert!(capped >= Duration::from_millis(500) && capped < Duration::from_millis(520));
        backoff.reset();
        let reset = backoff.next_delay();
        assert!(reset >= Duration::from_millis(100) && reset < Duration::from_millis(120));
    }

    #[test]
    fn jitter_with_zero_range_returns_zero() {
        let mut jitter = Jitter::from_entropy();
        assert_eq!(jitter.next_ms(0), 0);
        assert!(jitter.next_ms(10) < 10);
    }
}
