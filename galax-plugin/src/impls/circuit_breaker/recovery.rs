use std::time::{Duration, Instant};

pub struct RecoveryManager {
    pub(crate) open_since: Option<Instant>,
    pub(crate) half_open_success_count: usize,
    /// HalfOpen 状态下是否已有探测请求在途。
    pub(crate) probe_in_flight: bool,
    /// 在途探测的发起时刻,用于探测超时判定。
    pub(crate) probe_started_at: Option<Instant>,
    pub(crate) wait_duration: Duration,
    /// HalfOpen 探测超时阈值。
    pub(crate) probe_timeout: Duration,
}

impl RecoveryManager {
    pub fn new(wait_duration: Duration, probe_timeout: Duration) -> Self {
        Self {
            open_since: None,
            half_open_success_count: 0,
            probe_in_flight: false,
            probe_started_at: None,
            wait_duration,
            probe_timeout,
        }
    }

    pub fn check_cooldown(&self, now: Instant) -> bool {
        if let Some(open_time) = self.open_since {
            now.saturating_duration_since(open_time) >= self.wait_duration
        } else {
            false
        }
    }

    /// 返回当前 Open 冷却的结束时刻。
    pub fn open_until(&self) -> Option<Instant> {
        self.open_since
            .and_then(|open_since| open_since.checked_add(self.wait_duration))
    }

    pub fn check_probe_timeout(&self, now: Instant) -> bool {
        if self.probe_in_flight {
            if let Some(started) = self.probe_started_at {
                return now.saturating_duration_since(started) >= self.probe_timeout;
            }
        }
        false
    }

    pub fn record_probe_start(&mut self, now: Instant) {
        self.probe_in_flight = true;
        self.probe_started_at = Some(now);
    }

    /// 当前在途探测的发起时刻(无在途探测时为 None)。
    ///
    /// 供插件层在放行探测时快照到请求上下文,响应侧据此区分「本轮在途探测
    /// 的响应」与「已超时探测的迟到响应」(见 `BreakerProbeState`)。
    pub fn current_probe_started_at(&self) -> Option<Instant> {
        self.probe_started_at
    }

    pub fn reset_probe(&mut self) {
        self.probe_in_flight = false;
        self.probe_started_at = None;
    }

    pub fn enter_open(&mut self, now: Instant) {
        self.open_since = Some(now);
        self.reset_probe();
    }

    pub fn enter_half_open(&mut self, now: Instant) {
        self.half_open_success_count = 0;
        self.record_probe_start(now);
    }

    pub fn record_success(&mut self) -> usize {
        self.half_open_success_count += 1;
        self.half_open_success_count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cooldown_expired() {
        let mut manager = RecoveryManager::new(Duration::from_secs(15), Duration::from_secs(5));
        let now = Instant::now();
        assert!(!manager.check_cooldown(now));

        manager.enter_open(now);
        assert!(!manager.check_cooldown(now + Duration::from_secs(14)));
        assert!(manager.check_cooldown(now + Duration::from_secs(15)));
    }

    #[test]
    fn test_probe_timeout() {
        let mut manager =
            RecoveryManager::new(Duration::from_secs(15), Duration::from_millis(1000));
        let now = Instant::now();
        manager.enter_half_open(now);
        assert!(!manager.check_probe_timeout(now + Duration::from_millis(500)));
        assert!(manager.check_probe_timeout(now + Duration::from_millis(1000)));
    }

    #[test]
    fn test_record_success_flow() {
        let mut manager = RecoveryManager::new(Duration::from_secs(15), Duration::from_secs(5));
        let now = Instant::now();
        manager.enter_half_open(now);
        assert_eq!(manager.record_success(), 1);
        assert_eq!(manager.record_success(), 2);
        // 回归:再次进入 HalfOpen 必须重置成功计数(clear 已随死代码移除,
        // 生产路径的重置语义由 enter_half_open 承担)
        manager.enter_half_open(now + Duration::from_secs(20));
        assert_eq!(manager.half_open_success_count, 0);
    }
}
