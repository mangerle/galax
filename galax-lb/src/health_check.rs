use arc_swap::ArcSwap;
use std::sync::Arc;

/// 单实例健康状态机, 与 Pingora 的 `Health` 等价。
///
/// 内部包含:
/// - `healthy`: 当前是否健康
/// - `consecutive_counter`: 连续成功/失败计数, 用于防抖
///
/// 所有更新通过 `observe_health` 喂入探测结果,
/// 状态翻转由 `flip_threshold` 控制。
pub(crate) struct HealthState(ArcSwap<HealthInner>);

#[derive(Clone)]
struct HealthInner {
    healthy: bool,
    consecutive_counter: usize,
}

impl Default for HealthInner {
    fn default() -> Self {
        Self {
            healthy: true,
            consecutive_counter: 0,
        }
    }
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
    /// 当健康检查未启用时所有实例视为 ready。
    pub fn ready(&self) -> bool {
        self.0.load().healthy
    }

    /// 喂入一次探测结果。
    ///
    /// - `success`: `true` 表示探测成功, `false` 表示失败
    /// - `flip_threshold`: 翻转需要的连续计数
    ///
    /// 返回 `true` 表示健康状态发生了翻转(由健康→不健康 或 反之)。
    pub fn observe_health(&self, success: bool, flip_threshold: usize) -> bool {
        let h = self.0.load();
        if h.healthy != success {
            let mut new_h = (**h).clone();
            new_h.consecutive_counter += 1;
            if new_h.consecutive_counter >= flip_threshold {
                new_h.healthy = success;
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
