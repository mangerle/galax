use arc_swap::ArcSwap;
use std::sync::Arc;

/// 单实例健康状态机, 与 Pingora 的 `Health` 等价。
///
/// 内部包含:
/// - `healthy`: 当前健康状态, `None` 表示 Unknown(未知/未探测)
/// - `consecutive_counter`: 连续成功/失败计数, 用于防抖
///
/// 所有更新通过 `observe_health` 喂入探测结果,
/// 状态翻转由 `flip_threshold` 控制。
pub(crate) struct HealthState(ArcSwap<HealthInner>);

#[derive(Clone, Default)]
struct HealthInner {
    /// `Some(true)` 健康 / `Some(false)` 不健康 / `None` Unknown(未知,首探即定状态)。
    ///
    /// 默认 Unknown 而非 healthy:热更新/新实例若直接置 healthy,
    /// 死实例要攒满 consecutive_failure 次失败才被剔除,期间持续接流量。
    healthy: Option<bool>,
    consecutive_counter: usize,
}

impl Default for HealthState {
    fn default() -> Self {
        Self(ArcSwap::new(Arc::new(HealthInner::default())))
    }
}

impl Clone for HealthState {
    fn clone(&self) -> Self {
        let inner = self.0.load_full();
        Self(ArcSwap::new(inner))
    }
}

impl HealthState {
    /// 当前实例是否可用于服务流量。
    /// Unknown(None) 视为 ready(未探明不健康就不拦截),
    /// 与「健康检查未启用时所有实例视为 ready」的语义一致。
    pub fn ready(&self) -> bool {
        self.0.load().healthy.unwrap_or(true)
    }

    /// 是否已探明为不健康(健康状态已知且为 false)。
    ///
    /// 供探测方区分「从不健康恢复」与「首次探明健康」:Unknown 态首探成功
    /// 也触发状态翻转(observe_health 返回 true),但那是首次定状态而非恢复,
    /// HC_RECOVERIES 指标与「恢复健康」日志只应在已知不健康之后翻转时记录。
    pub fn known_unhealthy(&self) -> bool {
        matches!(self.0.load().healthy, Some(false))
    }

    /// 喂入一次探测结果。
    ///
    /// - `success`: `true` 表示探测成功, `false` 表示失败
    /// - `flip_threshold`: 翻转需要的连续计数
    ///
    /// 返回 `true` 表示健康状态发生了翻转(由健康→不健康 或 反之)。
    pub fn observe_health(&self, success: bool, flip_threshold: usize) -> bool {
        let h = self.0.load();
        let target = Some(success);
        // Unknown(None) 态没有历史基线:首次探测结果直接定状态(阈值视为 1)。
        // 否则热更新/新实例后,死实例要攒满 consecutive_failure 次失败才被剔除,
        // 期间 Unknown 被 ready() 视为可服务持续接流量。
        let threshold = if h.healthy.is_none() {
            1
        } else {
            flip_threshold
        };
        if h.healthy != target {
            let mut new_h = (**h).clone();
            new_h.consecutive_counter += 1;
            if new_h.consecutive_counter >= threshold {
                new_h.healthy = target;
                new_h.consecutive_counter = 0;
                self.0.store(Arc::new(new_h));
                return true;
            }
            self.0.store(Arc::new(new_h));
        } else if h.consecutive_counter > 0 {
            let mut new_h = (**h).clone();
            new_h.consecutive_counter = 0;
            self.0.store(Arc::new(new_h));
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unknown_first_probe_flips_immediately() {
        // Unknown 态首探即定状态(阈值视为 1):死实例 1 轮探测即剔除,
        // 不再需要攒满 consecutive_failure 次失败
        let s = HealthState::default();
        assert!(s.ready(), "Unknown 应视为 ready(未探明不健康就不拦截)");
        assert!(s.observe_health(false, 3), "Unknown 态首探失败应立即翻转");
        assert!(!s.ready());
        // 已探明不健康后,恢复仍需连续成功阈值,不能一探即恢复
        assert!(!s.observe_health(true, 2));
        assert!(!s.ready());
        assert!(s.observe_health(true, 2), "连续 2 次成功后才恢复");
        assert!(s.ready());
    }

    #[test]
    fn test_unknown_first_probe_success_sets_healthy() {
        let s = HealthState::default();
        assert!(s.observe_health(true, 3), "Unknown 态首探成功应立即置健康");
        assert!(s.ready());
    }

    #[test]
    fn test_known_state_requires_consecutive_count() {
        let s = HealthState::default();
        s.observe_health(false, 1); // 置为不健康
        assert!(!s.ready());
        // 已探明状态下,翻转必须攒满连续阈值
        assert!(!s.observe_health(true, 2));
        assert!(!s.ready());
        assert!(s.observe_health(true, 2), "连续 2 次成功才恢复");
        assert!(s.ready());
        // 健康态下失败计数同样需要阈值
        assert!(!s.observe_health(false, 3));
        assert!(s.ready());
        assert!(!s.observe_health(false, 3));
        assert!(s.ready());
        assert!(s.observe_health(false, 3), "连续 3 次失败才判死");
        assert!(!s.ready());
    }
}
