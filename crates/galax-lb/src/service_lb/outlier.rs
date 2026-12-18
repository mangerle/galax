use std::collections::HashSet;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use dashmap::DashMap;
use parking_lot::Mutex;

use crate::node::LbNode;

pub(super) const PASSIVE_FAILURE_THRESHOLD: u32 = 5;
const PASSIVE_EJECT_DURATION: Duration = Duration::from_secs(15);
const PASSIVE_EJECT_MS: u64 = 15_000;
/// 位打包布局：高 44 位为摘除到期相对毫秒（0 表示无摘除），低 20 位为连续失败计数。
const FAILURE_COUNT_BITS: u32 = 20;
const FAILURE_COUNT_MASK: u64 = (1 << FAILURE_COUNT_BITS) - 1;
const EXPIRY_SHIFT: u32 = FAILURE_COUNT_BITS;
const EXPIRY_MASK: u64 = (1u64 << (64 - EXPIRY_SHIFT)) - 1;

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

#[inline]
fn encode_expiry(expiry_ms: u64) -> u64 {
    if expiry_ms == 0 {
        0
    } else {
        expiry_ms.max(1) & EXPIRY_MASK
    }
}

#[inline]
fn pack_state(expiry_ms: u64, failures: u64) -> u64 {
    (encode_expiry(expiry_ms) << EXPIRY_SHIFT) | failures.min(FAILURE_COUNT_MASK)
}

#[inline]
fn decode_state(raw: u64) -> (u64, u64) {
    (raw >> EXPIRY_SHIFT, raw & FAILURE_COUNT_MASK)
}

/// 单实例被动健康状态的位打包原子槽位。
///
/// # 设计原理（Why）
/// 失败风暴期间每个失败请求都会上报结果；若每次都获取全表互斥锁并重建门控快照，
/// 锁竞争与堆分配会叠加放大故障期的尾延迟。将“连续失败计数 + 摘除到期时刻”打包进
/// 单个 `AtomicU64` 后，热路径只需对分片表做无锁读与 CAS，锁与门控重建仅发生在
/// 首次跟踪、触发摘除、恢复与过期清理等低频结构变化点。
#[derive(Default)]
struct PassiveOutlierSlot {
    state: AtomicU64,
}

struct FailureOutcome {
    /// 实例从空闲进入被跟踪状态，或到期状态被清除，需要重建快照门控。
    gate_changed: bool,
    /// 本次失败触发临时摘除，需要重编健康后端快照。
    ejected: bool,
}

struct SuccessOutcome {
    /// 槽位状态从非零被清零，需要重建快照门控。
    changed: bool,
    /// 此前处于摘除状态，恢复后需要重编健康后端快照。
    was_ejected: bool,
}

impl PassiveOutlierSlot {
    fn record_failure(&self, now_ms: u64) -> FailureOutcome {
        let mut raw = self.state.load(Ordering::Relaxed);
        loop {
            let (expiry_ms, failures) = decode_state(raw);
            let active_ejection = expiry_ms > 0 && expiry_ms > now_ms;
            let newly_tracked = expiry_ms == 0 && failures == 0;
            let expiry_cleared = expiry_ms > 0 && !active_ejection;
            let (next_expiry, next_failures, ejected) = if active_ejection {
                (expiry_ms, failures.saturating_add(1), false)
            } else {
                let incremented = failures.saturating_add(1);
                if incremented >= u64::from(PASSIVE_FAILURE_THRESHOLD) {
                    (
                        encode_expiry(now_ms.saturating_add(PASSIVE_EJECT_MS)),
                        0,
                        true,
                    )
                } else {
                    (0, incremented, false)
                }
            };
            let next_raw = pack_state(next_expiry, next_failures);
            match self.state.compare_exchange_weak(
                raw,
                next_raw,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return FailureOutcome {
                        gate_changed: newly_tracked || ejected || expiry_cleared,
                        ejected,
                    };
                }
                Err(actual) => raw = actual,
            }
        }
    }

    fn record_success(&self) -> SuccessOutcome {
        let mut raw = self.state.load(Ordering::Relaxed);
        loop {
            let (expiry_ms, failures) = decode_state(raw);
            if expiry_ms == 0 && failures == 0 {
                return SuccessOutcome {
                    changed: false,
                    was_ejected: false,
                };
            }
            match self
                .state
                .compare_exchange_weak(raw, 0, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => {
                    return SuccessOutcome {
                        changed: true,
                        was_ejected: expiry_ms != 0,
                    };
                }
                Err(actual) => raw = actual,
            }
        }
    }
}

/// 被动异常节点摘除（Outlier Detection）状态机。
///
/// # 设计原理（Why）
/// 1. 无异常时热路径成功请求仅需 1 次 `has_outliers` 原子读，零锁零时钟查询；
/// 2. 失败/成功仅更新 `DashMap` 分片中的单实例原子槽位，不再持有全表互斥锁或逐请求
///    分配构造 `tracked_ids` 快照；门控快照只在首次跟踪、摘除、恢复、过期等低频状态
///    转移时串行重建；
/// 3. 过滤节点集合时内置 Fail-Open 兜底，防止全部活跃实例被被动摘除后引发雪崩。
pub(super) struct PassiveOutlierTracker {
    /// 实例 ID -> 位打包原子状态槽位（分片锁仅保护表结构，槽位访问无锁）。
    states: DashMap<String, PassiveOutlierSlot>,
    /// 仅在门控快照重建时串行化，避免低频结构变化并发写入重复分配。
    gate_lock: Mutex<()>,
    has_outliers: AtomicBool,
    tracked_ids: ArcSwap<Box<[Box<str>]>>,
    next_expiry_ms: AtomicU64,
}

impl PassiveOutlierTracker {
    pub(super) fn new() -> Self {
        Self {
            states: DashMap::new(),
            gate_lock: Mutex::new(()),
            has_outliers: AtomicBool::new(false),
            tracked_ids: ArcSwap::new(Arc::new(Box::new([]))),
            next_expiry_ms: AtomicU64::new(0),
        }
    }

    /// 基于当前分片表重建无锁快路径门控（仅低频结构变化触发）。
    fn refresh_gate(&self) {
        let _guard = self.gate_lock.lock();
        let mut ids: Vec<Box<str>> = Vec::with_capacity(self.states.len());
        let mut next_expiry = 0u64;
        for entry in self.states.iter() {
            let (expiry_ms, failures) = decode_state(entry.value().state.load(Ordering::Relaxed));
            if expiry_ms > 0 || failures > 0 {
                ids.push(entry.key().as_str().into());
                if expiry_ms > 0 && (next_expiry == 0 || expiry_ms < next_expiry) {
                    next_expiry = expiry_ms;
                }
            }
        }
        if ids.is_empty() {
            self.tracked_ids.store(Arc::new(Box::new([])));
            self.next_expiry_ms.store(0, Ordering::Release);
            self.has_outliers.store(false, Ordering::Release);
        } else {
            self.tracked_ids.store(Arc::new(ids.into()));
            self.next_expiry_ms.store(next_expiry, Ordering::Release);
            self.has_outliers.store(true, Ordering::Release);
        }
    }

    /// 清理所有已到期摘除状态，返回是否发生过状态恢复。
    fn expire_due(&self, now_ms: u64) -> bool {
        let mut cleared = false;
        let mut remove_keys: Vec<String> = Vec::with_capacity(self.states.len());
        for entry in self.states.iter() {
            let raw = entry.value().state.load(Ordering::Relaxed);
            let (expiry_ms, failures) = decode_state(raw);
            if expiry_ms == 0 || expiry_ms > now_ms {
                continue;
            }
            let next_raw = pack_state(0, failures);
            if entry
                .value()
                .state
                .compare_exchange(raw, next_raw, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                cleared = true;
                if failures == 0 {
                    remove_keys.push(entry.key().clone());
                }
            }
        }
        // 迭代结束后再移除零状态条目，避免遍历同一 DashMap 时重入写锁。
        for key in remove_keys {
            self.remove_zero_state(&key);
        }
        if cleared {
            self.refresh_gate();
        }
        cleared
    }

    /// 仅在槽位仍为零状态时移除键，避免与并发失败写入竞态丢失计数。
    fn remove_zero_state(&self, instance_id: &str) {
        self.states.remove_if(instance_id, |_, slot| {
            slot.state.load(Ordering::Acquire) == 0
        });
    }

    /// 实例快照更新后清理已不在当前节点集合中的被动摘除状态。
    ///
    /// 连续失败但尚未摘除、或已下线不再承载流量的实例条目不会自行清零；
    /// 不随实例快照清理会导致动态实例 churn 下状态表与 tracked_ids 持续膨胀。
    pub(super) fn retain_nodes(&self, nodes: &[Arc<LbNode>]) {
        // 不能依赖 has_outliers 快路径早退：record_failure 与 refresh_gate 之间存在窗口，
        // 首次失败槽位已写入但门控尚未置位时清理会被跳过，随后 refresh_gate 会保留已下线实例。
        if self.states.is_empty() {
            return;
        }
        let active_ids: HashSet<&str> = nodes
            .iter()
            .map(|node| node.instance.instance_id.as_str())
            .collect();
        let stale_keys: Vec<String> = self
            .states
            .iter()
            .filter(|entry| !active_ids.contains(entry.key().as_str()))
            .map(|entry| entry.key().clone())
            .collect();
        if stale_keys.is_empty() {
            return;
        }
        for key in stale_keys {
            self.states.remove(&key);
        }
        self.refresh_gate();
    }

    /// 清理指定实例 ID 的被动摘除状态（实例端点变更后旧故障历史不再代表新端点）。
    pub(super) fn reset_instances(&self, instance_ids: &HashSet<String>) {
        if instance_ids.is_empty() {
            return;
        }
        let mut removed = false;
        for id in instance_ids {
            if self.states.remove(id).is_some() {
                removed = true;
            }
        }
        if removed {
            self.refresh_gate();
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
            // 仅在存在到期摘除任务时才读取单调时钟，保持无异常/无到期快速路径的零时钟查询。
            let now_ms = (next_expiry != 0).then(monotonic_now_ms);
            let expiry_due = now_ms.is_some_and(|now| now >= next_expiry);
            if !expiry_due {
                let tracked = self.tracked_ids.load();
                if !tracked.iter().any(|id| id.as_ref() == instance_id) {
                    return false;
                }
            }
            let mut need_rebuild = false;
            if expiry_due && let Some(now_ms) = now_ms {
                need_rebuild |= self.expire_due(now_ms);
            }
            let Some(slot) = self.states.get(instance_id) else {
                return need_rebuild;
            };
            let outcome = slot.record_success();
            drop(slot);
            if outcome.changed {
                self.refresh_gate();
                self.remove_zero_state(instance_id);
                if outcome.was_ejected {
                    need_rebuild = true;
                }
            }
            return need_rebuild;
        }

        let now_ms = monotonic_now_ms();
        let next_expiry = self.next_expiry_ms.load(Ordering::Acquire);
        let expiry_due = next_expiry != 0 && now_ms >= next_expiry;
        let mut need_rebuild = if expiry_due {
            self.expire_due(now_ms)
        } else {
            false
        };
        let outcome = match self.states.get(instance_id) {
            Some(slot) => {
                let outcome = slot.record_failure(now_ms);
                drop(slot);
                outcome
            }
            None => {
                let slot = self.states.entry(instance_id.to_string()).or_default();
                let outcome = slot.record_failure(now_ms);
                drop(slot);
                outcome
            }
        };
        if outcome.gate_changed {
            self.refresh_gate();
        }
        if outcome.ejected {
            need_rebuild = true;
            log::warn!(
                "被动健康检查: 服务 [{}] 实例 [{}] 连续失败 {} 次，临时摘除 {}s",
                service_name,
                instance_id,
                PASSIVE_FAILURE_THRESHOLD,
                PASSIVE_EJECT_DURATION.as_secs()
            );
        }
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
        let now_ms = monotonic_now_ms();
        let next_expiry = self.next_expiry_ms.load(Ordering::Acquire);
        if next_expiry != 0 && now_ms >= next_expiry {
            self.expire_due(now_ms);
            if !self.has_outliers.load(Ordering::Acquire) {
                return active_healthy;
            }
        }
        let ejected: HashSet<String> = self
            .states
            .iter()
            .filter_map(|entry| {
                let (expiry_ms, _) = decode_state(entry.value().state.load(Ordering::Relaxed));
                (expiry_ms > now_ms).then(|| entry.key().clone())
            })
            .collect();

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
        let now_ms = monotonic_now_ms();
        let expired_ms = now_ms.saturating_sub(1).max(1);
        if let Some(slot) = self.states.get(instance_id) {
            let raw = slot.state.load(Ordering::Relaxed);
            let (_, failures) = decode_state(raw);
            let next = pack_state(expired_ms, failures);
            let _ = slot
                .state
                .compare_exchange(raw, next, Ordering::AcqRel, Ordering::Relaxed);
        }
        self.refresh_gate();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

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
        assert!(
            !tracker.states.contains_key("gone"),
            "已移除实例状态应被清理"
        );
        assert!(
            tracker.states.contains_key("stay"),
            "仍存在的实例状态应保留"
        );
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
        assert!(tracker.states.is_empty());
    }

    #[test]
    fn test_remove_zero_state_preserves_fresh_failure() {
        let tracker = PassiveOutlierTracker::new();
        tracker
            .states
            .insert("a".to_string(), PassiveOutlierSlot::default());
        {
            let slot = tracker.states.get("a").expect("槽位应存在");
            slot.state.store(pack_state(0, 1), Ordering::Release);
        }

        tracker.remove_zero_state("a");
        let kept = tracker
            .states
            .get("a")
            .expect("并发新写入的失败计数不得被删除");
        assert_eq!(
            decode_state(kept.state.load(Ordering::Acquire)),
            (0, 1),
            "零状态条件不满足时不得移除槽位"
        );
        drop(kept);

        {
            let slot = tracker.states.get("a").expect("槽位应存在");
            slot.state.store(0, Ordering::Release);
        }
        tracker.remove_zero_state("a");
        assert!(
            !tracker.states.contains_key("a"),
            "槽位确为零状态时过期清理应正常回收"
        );
    }

    #[test]
    fn test_expire_due_clears_expiry_and_preserves_failure_state() {
        let tracker = PassiveOutlierTracker::new();
        let now_ms = monotonic_now_ms();
        let expired_ms = now_ms.saturating_sub(10).max(1);
        for (id, failures) in [("expired-zero", 0u64), ("expired-failures", 2u64)] {
            tracker
                .states
                .insert(id.to_string(), PassiveOutlierSlot::default());
            let slot = tracker.states.get(id).expect("槽位应存在");
            slot.state
                .store(pack_state(expired_ms, failures), Ordering::Release);
        }
        tracker.refresh_gate();
        assert_ne!(tracker.next_expiry_ms.load(Ordering::Acquire), 0);

        assert!(tracker.expire_due(now_ms), "应清理到期的摘除状态");
        assert!(
            !tracker.states.contains_key("expired-zero"),
            "零失败到期条目应被移除"
        );
        {
            let kept = tracker
                .states
                .get("expired-failures")
                .expect("携带失败计数的条目应保留");
            assert_eq!(
                decode_state(kept.state.load(Ordering::Acquire)),
                (0, 2),
                "过期清理必须保留连续失败计数"
            );
        }
        let tracked = tracker.tracked_ids.load();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked[0].as_ref(), "expired-failures");
        assert_eq!(
            tracker.next_expiry_ms.load(Ordering::Acquire),
            0,
            "无剩余摘除任务时到期门控应归零"
        );
    }

    #[test]
    fn test_success_clears_tracked_failure_without_rebuilding() {
        let tracker = PassiveOutlierTracker::new();
        assert!(
            !tracker.record_outcome("svc", "a", false),
            "未达到摘除阈值的单次失败无需重建快照"
        );
        assert!(tracker.has_outliers.load(Ordering::Acquire));
        assert_eq!(
            tracker.next_expiry_ms.load(Ordering::Acquire),
            0,
            "未触发摘除时不存在到期任务"
        );

        assert!(
            !tracker.record_outcome("svc", "a", true),
            "清零未摘除的失败计数无需重建健康快照"
        );
        assert!(tracker.states.is_empty(), "成功请求应清除零槽位状态");
        assert!(!tracker.has_outliers.load(Ordering::Acquire));
        assert!(tracker.tracked_ids.load().is_empty());
    }

    #[test]
    fn retain_nodes_removes_stale_slot_even_before_gate_refresh() {
        let tracker = PassiveOutlierTracker::new();
        tracker.states.insert(
            "stale-node".to_string(),
            PassiveOutlierSlot {
                state: AtomicU64::new(pack_state(0, 1)),
            },
        );
        assert!(!tracker.has_outliers.load(Ordering::Acquire));
        tracker.retain_nodes(&[]);
        assert!(
            !tracker.states.contains_key("stale-node"),
            "即使门控尚未刷新，实例快照清理也必须移除已下线的被动故障槽位"
        );
    }
}
