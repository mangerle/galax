//! 统一的重试退避、随机抖动与可取消睡眠原语。
//!
//! # 设计原理（Why）
//! 配置仓库重载、etcd Watch 重连与服务发现后台轮询/首拉重试共享同一套指数退避封顶、
//! 错峰抖动与停机感知等待逻辑，避免各 crate 各自实现并逐步演化出不一致的行为。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

/// 轻量确定性伪随机抖动源（LCG）。
///
/// 多网关实例同时轮询或重连时，固定间隔会形成同步尖峰；使用按进程熵初始化的
/// 抖动错开各实例。该实现不追求密码学随机性，仅用于错峰。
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
    /// 构造退避器；`max` 小于 `min` 时按 `min` 处理，`jitter_max_ms` 为 0 时退化为确定性指数退避。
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
        self.next_base = self.next_base.saturating_mul(2).min(self.max);
        base + Duration::from_millis(self.jitter.next_ms(self.jitter_max_ms))
    }

    /// 重置回最小退避档位（连接恢复稳定或重试成功后调用）。
    pub fn reset(&mut self) {
        self.next_base = self.min;
    }
}

/// 在停机令牌与等待时长之间二选一；收到停机信号立即返回 `false`，自然到期返回 `true`。
pub async fn sleep_or_shutdown(shutdown: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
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
    fn retry_backoff_without_jitter_is_deterministic() {
        let mut backoff = RetryBackoff::new(Duration::from_secs(1), Duration::from_secs(5), 0);
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
        assert_eq!(backoff.next_delay(), Duration::from_secs(2));
        assert_eq!(backoff.next_delay(), Duration::from_secs(4));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        assert_eq!(backoff.next_delay(), Duration::from_secs(5));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_secs(1));
    }

    #[test]
    fn jitter_with_zero_range_returns_zero() {
        let mut jitter = Jitter::from_entropy();
        assert_eq!(jitter.next_ms(0), 0);
        assert!(jitter.next_ms(10) < 10);
    }

    #[tokio::test]
    async fn sleep_or_shutdown_wakes_immediately_on_cancel() {
        let token = CancellationToken::new();
        token.cancel();
        let completed = tokio::time::timeout(
            Duration::from_millis(100),
            sleep_or_shutdown(&token, Duration::from_secs(60)),
        )
        .await
        .expect("取消后 sleep_or_shutdown 必须立即返回");
        assert!(!completed);
    }
}
