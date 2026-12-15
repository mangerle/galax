use std::time::Duration;

/// 指数退避重试器：等待时长从 `min` 起倍增并封顶 `max`。
///
/// 拉取型发现源在轮询失败后使用，避免远端不可达时按固定高频间隔反复冲击；
/// 拉取成功或恢复稳定后调用 [`reset`](Self::reset) 回到最小档位。
#[derive(Debug, Clone)]
pub(crate) struct RetryBackoff {
    min: Duration,
    max: Duration,
    next_base: Duration,
}

impl RetryBackoff {
    /// 构造退避器；`max` 小于 `min` 时按 `min` 处理。
    pub(crate) fn new(min: Duration, max: Duration) -> Self {
        Self {
            min,
            max: max.max(min),
            next_base: min,
        }
    }

    /// 返回本次等待时长，并推进下一档指数退避。
    pub(crate) fn next_delay(&mut self) -> Duration {
        let base = self.next_base;
        self.next_base = self.next_base.saturating_mul(2).min(self.max);
        base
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
        let mut backoff = RetryBackoff::new(Duration::from_secs(1), Duration::from_secs(5));
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(4));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
    }
}
