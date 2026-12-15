use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 轻量确定性伪随机抖动源（LCG）。
///
/// 多网关实例同时轮询或重连时，固定间隔会形成同步尖峰；使用按进程熵初始化的
/// 抖动错开各实例。该实现不追求密码学随机性，仅用于错峰。
#[derive(Debug, Clone)]
pub(crate) struct Jitter {
    state: u64,
}

impl Jitter {
    /// 使用当前时间与进程号构造抖动源。
    pub(crate) fn from_entropy() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let seed = nanos ^ (u64::from(std::process::id()) << 32) ^ 1;
        Self { state: seed }
    }

    /// 返回 `[0, max_ms)` 范围内的伪随机毫秒数；`max_ms == 0` 时返回 0。
    pub(crate) fn next_ms(&mut self, max_ms: u64) -> u64 {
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

/// 指数退避重试器：等待时长从 `min` 起倍增并封顶 `max`，可叠加随机抖动。
///
/// 拉取型发现源在轮询失败后使用，避免远端不可达时按固定高频间隔反复冲击；
/// 拉取成功或恢复稳定后调用 [`reset`](Self::reset) 回到最小档位。
#[derive(Debug, Clone)]
pub(crate) struct RetryBackoff {
    min: Duration,
    max: Duration,
    next_base: Duration,
    jitter_max_ms: u64,
    jitter: Jitter,
}

impl RetryBackoff {
    /// 构造带随机抖动的退避器；`jitter_max_ms` 为 0 时退化为固定指数退避。
    pub(crate) fn with_jitter(min: Duration, max: Duration, jitter_max_ms: u64) -> Self {
        Self {
            min,
            max: max.max(min),
            next_base: min,
            jitter_max_ms,
            jitter: Jitter::from_entropy(),
        }
    }

    /// 返回本次等待时长（当前档位 + 抖动），并推进下一档指数退避。
    pub(crate) fn next_delay(&mut self) -> Duration {
        let base = self.next_base;
        self.next_base = self.next_base.saturating_mul(2).min(self.max);
        base + Duration::from_millis(self.jitter.next_ms(self.jitter_max_ms))
    }

    /// 重置回最小退避档位。
    pub(crate) fn reset(&mut self) {
        self.next_base = self.min;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_caps_and_resets() {
        let mut backoff =
            RetryBackoff::with_jitter(Duration::from_secs(1), Duration::from_secs(5), 0);
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(4));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
    }

    #[test]
    fn jitter_stays_within_range_and_zero_max_is_deterministic() {
        let mut jitter = Jitter::from_entropy();
        for _ in 0..100 {
            assert!(jitter.next_ms(250) < 250);
        }
        assert_eq!(jitter.next_ms(0), 0);
    }

    #[test]
    fn jittered_backoff_adds_bounded_delay() {
        let mut backoff =
            RetryBackoff::with_jitter(Duration::from_secs(1), Duration::from_secs(5), 250);
        for _ in 0..8 {
            let delay = backoff.next_delay();
            assert!(delay >= Duration::from_secs(1));
            assert!(delay < Duration::from_millis(5250));
        }
    }
}
