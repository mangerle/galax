use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use parking_lot::Mutex;

use crate::node::LbNode;

pub(super) const PASSIVE_FAILURE_THRESHOLD: u32 = 5;
const PASSIVE_EJECT_DURATION: Duration = Duration::from_secs(15);

/// 返回进程单调基准时间点（毫秒级原子门控用，避免每请求持锁比较 `Instant`）。
fn monotonic_epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// 将 `Instant` 转为相对基准时间点的正毫秒数（最小为 1，保留 0 表示“无到期任务”）。
#[inline]
fn instant_to_epoch_ms(ts: Instant) -> u64 {
    let base = monotonic_epoch();
    let ms = ts.saturating_duration_since(base).as_millis();
    u64::try_from(ms).unwrap_or(u64::MAX).max(1)
}

#[inline]
fn monotonic_now_ms() -> u64 {
    instant_to_epoch_ms(Instant::now())
}

#[derive(Default)]
struct PassiveOutlierState {
    consecutive_failures: u32,
    ejected_until: Option<Instant>,
}

/// 被动异常节点摘除（Outlier Detection）状态机。
///
/// # 设计原理（Why）
/// 1. 无异常时热路径成功请求仅需 1 次 `Relaxed` 原子读，零锁零时钟查询；
/// 2. 个别节点处于连续失败或 15s 摘除期时，其余健康节点的成功请求仅比对 `next_expiry_ms`
///    与极短 `tracked_ids` 快照即直接返回，消除单节点偶发故障引发全服务 200k QPS 撞锁雪崩；
/// 3. 过滤节点集合时内置 Fail-Open 兜底，防止全部活跃实例被被动摘除后引发雪崩。
pub(super) struct PassiveOutlierTracker {
    states: Mutex<HashMap<String, PassiveOutlierState>>,
    has_outliers: AtomicBool,
    tracked_ids: ArcSwap<Box<[Box<str>]>>,
    next_expiry_ms: AtomicU64,
}

impl PassiveOutlierTracker {
    pub(super) fn new() -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
            has_outliers: AtomicBool::new(false),
            tracked_ids: ArcSwap::new(Arc::new(Box::new([]))),
            next_expiry_ms: AtomicU64::new(0),
        }
    }

    /// 在持有 `states` 锁的前提下同步更新无锁快路径门控。
    fn sync_fast_gate(&self, states: &HashMap<String, PassiveOutlierState>) {
        if states.is_empty() {
            self.tracked_ids.store(Arc::new(Box::new([])));
            self.next_expiry_ms.store(0, Ordering::Release);
            self.has_outliers.store(false, Ordering::Release);
            return;
        }
        let ids: Box<[Box<str>]> = states.keys().map(|id| id.as_str().into()).collect();
        let next_expiry = states
            .values()
            .filter_map(|st| st.ejected_until)
            .min()
            .map(instant_to_epoch_ms)
            .unwrap_or(0);
        self.tracked_ids.store(Arc::new(ids));
        self.next_expiry_ms.store(next_expiry, Ordering::Release);
        self.has_outliers.store(true, Ordering::Release);
    }

    /// 实例快照更新后清理已不在当前节点集合中的被动摘除状态。
    ///
    /// 连续失败但尚未摘除、或已下线不再承载流量的实例条目不会自行清零；
    /// 不随实例快照清理会导致动态实例 churn 下状态表与 tracked_ids 持续膨胀。
    pub(super) fn retain_nodes(&self, nodes: &[Arc<LbNode>]) {
        if !self.has_outliers.load(Ordering::Acquire) {
            return;
        }
        let active_ids: HashSet<&str> = nodes
            .iter()
            .map(|node| node.instance.instance_id.as_str())
            .collect();
        let mut states = self.states.lock();
        if states.is_empty() {
            return;
        }
        states.retain(|id, _| active_ids.contains(id.as_str()));
        self.sync_fast_gate(&states);
    }

    /// 清理指定实例 ID 的被动摘除状态（实例端点变更后旧故障历史不再代表新端点）。
    pub(super) fn reset_instances(&self, instance_ids: &HashSet<String>) {
        if instance_ids.is_empty() {
            return;
        }
        let mut states = self.states.lock();
        if states.is_empty() {
            return;
        }
        let before = states.len();
        states.retain(|id, _| !instance_ids.contains(id));
        if states.len() != before {
            self.sync_fast_gate(&states);
        }
    }

    /// 记录一次上游请求结果；返回是否触发了节点摘除或恢复、需要重编健康快照。
    pub(super) fn record_outcome(
        &self,
        service_name: &str,
        instance_id: &str,
        success: bool,
    ) -> bool {
        if success {
            if !self.has_outliers.load(Ordering::Acquire) {
                return false;
            }
            let next_expiry = self.next_expiry_ms.load(Ordering::Acquire);
            let expiry_due = next_expiry != 0 && monotonic_now_ms() >= next_expiry;
            if !expiry_due {
                let tracked = self.tracked_ids.load();
                if !tracked.iter().any(|id| id.as_ref() == instance_id) {
                    return false;
                }
            }
        }

        let now = Instant::now();
        let mut need_rebuild = false;
        let mut states = self.states.lock();
        if success {
            if let Some(st) = states.get_mut(instance_id) {
                let was_ejected = st.ejected_until.is_some();
                st.consecutive_failures = 0;
                st.ejected_until = None;
                if was_ejected {
                    need_rebuild = true;
                }
            }
            states.retain(|_, st| {
                if st.ejected_until.is_some_and(|t| now >= t) {
                    st.ejected_until = None;
                    need_rebuild = true;
                }
                st.consecutive_failures > 0 || st.ejected_until.is_some()
            });
        } else {
            {
                let entry = states.entry(instance_id.to_string()).or_default();
                entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                if entry.consecutive_failures >= PASSIVE_FAILURE_THRESHOLD
                    && entry.ejected_until.is_none_or(|t| now >= t)
                {
                    entry.ejected_until = Some(now + PASSIVE_EJECT_DURATION);
                    entry.consecutive_failures = 0;
                    need_rebuild = true;
                    log::warn!(
                        "被动健康检查: 服务 [{}] 实例 [{}] 连续失败 {} 次，临时摘除 {}s",
                        service_name,
                        instance_id,
                        PASSIVE_FAILURE_THRESHOLD,
                        PASSIVE_EJECT_DURATION.as_secs()
                    );
                }
            }
            states.retain(|id, st| {
                if id != instance_id && st.ejected_until.is_some_and(|t| now >= t) {
                    st.ejected_until = None;
                    need_rebuild = true;
                }
                id == instance_id || st.consecutive_failures > 0 || st.ejected_until.is_some()
            });
        }
        self.sync_fast_gate(&states);
        need_rebuild
    }

    /// 在主动健康过滤结果基础上叠加被动摘除与全灭 Fail-Open 兜底。
    pub(super) fn filter_active_healthy(
        &self,
        service_name: &str,
        active_healthy: Vec<Arc<LbNode>>,
    ) -> Vec<Arc<LbNode>> {
        if active_healthy.is_empty() || !self.has_outliers.load(Ordering::Acquire) {
            return active_healthy;
        }
        let now = Instant::now();
        let ejected: HashSet<String> = {
            let mut states = self.states.lock();
            states.retain(|_, st| {
                st.consecutive_failures > 0 || st.ejected_until.is_some_and(|t| t > now)
            });
            self.sync_fast_gate(&states);
            if states.is_empty() {
                return active_healthy;
            }
            states
                .iter()
                .filter(|(_, st)| st.ejected_until.is_some_and(|until| now < until))
                .map(|(id, _)| id.clone())
                .collect()
        };

        if ejected.is_empty() {
            return active_healthy;
        }

        let after_passive: Vec<Arc<LbNode>> = active_healthy
            .iter()
            .filter(|n| !ejected.contains(&n.instance.instance_id))
            .cloned()
            .collect();

        if after_passive.is_empty() {
            log::warn!(
                "被动健康检查全灭保护（Fail-Open）: 服务 [{}] 全部 {} 个活跃实例均触发被动摘除，回退放行以避免雪崩",
                service_name,
                active_healthy.len()
            );
            return active_healthy;
        }
        after_passive
    }

    #[cfg(test)]
    pub(super) fn expire_ejection_for_test(&self, instance_id: &str) {
        let mut states = self.states.lock();
        if let Some(st) = states.get_mut(instance_id) {
            st.ejected_until = Some(Instant::now() - Duration::from_secs(1));
        }
        self.sync_fast_gate(&states);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_model::ServiceInstance;

    fn test_node(id: &str) -> Arc<LbNode> {
        Arc::new(LbNode::new(Arc::new(ServiceInstance {
            instance_id: id.to_string(),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: HashMap::new(),
            weight: 100,
            sni_host: None,
        })))
    }

    #[test]
    fn test_retain_nodes_prunes_removed_instances() {
        let tracker = PassiveOutlierTracker::new();
        tracker.record_outcome("svc", "gone", false);
        tracker.record_outcome("svc", "stay", false);
        assert!(tracker.has_outliers.load(Ordering::Acquire));

        tracker.retain_nodes(&[test_node("stay")]);
        {
            let states = tracker.states.lock();
            assert!(!states.contains_key("gone"), "已移除实例状态应被清理");
            assert!(states.contains_key("stay"), "仍存在的实例状态应保留");
        }
        let tracked = tracker.tracked_ids.load();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].as_ref(), "stay");
    }

    #[test]
    fn test_retain_nodes_clears_fast_gate_when_all_removed() {
        let tracker = PassiveOutlierTracker::new();
        for _ in 0..PASSIVE_FAILURE_THRESHOLD {
            tracker.record_outcome("svc", "gone", false);
        }
        assert!(tracker.has_outliers.load(Ordering::Acquire));
        assert_ne!(tracker.next_expiry_ms.load(Ordering::Acquire), 0);

        tracker.retain_nodes(&[]);
        assert!(!tracker.has_outliers.load(Ordering::Acquire));
        assert_eq!(tracker.next_expiry_ms.load(Ordering::Acquire), 0);
        assert!(tracker.tracked_ids.load().is_empty());
        assert!(tracker.states.lock().is_empty());
    }
}
