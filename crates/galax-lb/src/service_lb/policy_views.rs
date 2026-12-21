//! 多代际策略视图缓存：隔离旧运行代际的固定策略选择器视图与 TTL 淘汰逻辑。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use arc_swap::ArcSwapOption;
use galax_model::LbPolicy;

use crate::compiled::CompiledBackendSet;

/// 非当前基准策略视图的空闲驱逐 TTL（秒）。
///
/// 旧运行代际在配置切换后通常在数秒至数分钟内排空，超过该空闲窗口未再被访问的
/// 历史策略视图将在下次快照刷新时自动驱逐，避免长跑后持续重编已淘汰策略视图。
pub(super) const POLICY_VIEW_TTL_SECS: u64 = 300;

/// 固定枚举槽位数量，与 [`LbPolicy`] 的 7 个变体一一对应。
const POLICY_SLOT_COUNT: usize = 7;

#[inline]
const fn policy_slot_index(policy: LbPolicy) -> usize {
    match policy {
        LbPolicy::RoundRobin => 0,
        LbPolicy::Random => 1,
        LbPolicy::WeightedRoundRobin => 2,
        LbPolicy::WeightedRandom => 3,
        LbPolicy::LeastConnections => 4,
        LbPolicy::PowerOfTwoChoices => 5,
        LbPolicy::ConsistentHash => 6,
    }
}

/// 缓存的非基准策略视图条目，记录最近访问时间以支持 TTL 自动驱逐。
struct PolicyViewEntry {
    view: Arc<CompiledBackendSet>,
    /// 相对缓存创建时间的最近访问单调秒数。
    last_access_secs: AtomicU64,
    /// 该视图编译时对应的健康快照代际；与当前代际不一致时在下次访问时按需惰性重编。
    generation: u64,
}

/// 多代际策略视图缓存。
///
/// # 设计原理（Why）
/// `LbPolicy` 仅有 7 个固定变体，且绝大多数服务从未切换策略。旧实现为每个服务常驻分配
/// 一个 64 分片 `DashMap`，内存浪费且命中路径需执行哈希查找。本实现改为按需懒初始化的
/// 7 槽 `[ArcSwapOption<PolicyViewEntry>; 7]`：未切换策略的服务零额外堆分配，命中路径无锁零哈希。
pub(super) struct PolicyViewCache {
    created_at: Instant,
    slots: OnceLock<Box<[ArcSwapOption<PolicyViewEntry>; POLICY_SLOT_COUNT]>>,
    /// 健康节点快照代际，每次发布新编译快照递增，驱动策略视图按需惰性刷新。
    generation: AtomicU64,
}

impl PolicyViewCache {
    pub(super) fn new() -> Self {
        Self {
            created_at: Instant::now(),
            slots: OnceLock::new(),
            generation: AtomicU64::new(0),
        }
    }

    #[inline]
    fn elapsed_secs(&self) -> u64 {
        self.created_at.elapsed().as_secs()
    }

    fn init_slots(&self) -> &[ArcSwapOption<PolicyViewEntry>; POLICY_SLOT_COUNT] {
        self.slots
            .get_or_init(|| Box::new(std::array::from_fn(|_| ArcSwapOption::empty())))
    }

    /// 读取当前代际下仍新鲜的非基准策略视图，并刷新其访问时间。
    pub(super) fn get_current(&self, policy: LbPolicy) -> Option<Arc<CompiledBackendSet>> {
        let slots = self.slots.get()?;
        let generation = self.generation.load(Ordering::Acquire);
        let guard = slots[policy_slot_index(policy)].load();
        let entry = guard.as_ref()?;
        if entry.generation != generation {
            return None;
        }
        entry
            .last_access_secs
            .store(self.elapsed_secs(), Ordering::Relaxed);
        Some(Arc::clone(&entry.view))
    }

    /// 写入指定策略的当前代际视图快照。
    pub(super) fn store(&self, policy: LbPolicy, view: Arc<CompiledBackendSet>) {
        let slots = self.init_slots();
        slots[policy_slot_index(policy)].store(Some(Arc::new(PolicyViewEntry {
            view,
            last_access_secs: AtomicU64::new(self.elapsed_secs()),
            generation: self.generation.load(Ordering::Acquire),
        })));
    }

    /// 移除指定策略的视图缓存（例如策略已升级为基准策略，不再保留重复副本）。
    pub(super) fn remove(&self, policy: LbPolicy) {
        if let Some(slots) = self.slots.get() {
            slots[policy_slot_index(policy)].store(None);
        }
    }

    /// 健康快照更新后推进代际号，并驱逐超过 TTL 未被访问的历史视图。
    ///
    /// 活跃视图在下次命中时依据代际号按需惰性重编，避免每次快照刷新为所有旧策略
    /// 全量重建 WRR/哈希环。
    pub(super) fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.prune_expired();
    }

    fn prune_expired(&self) {
        let Some(slots) = self.slots.get() else {
            return;
        };
        let now_secs = self.elapsed_secs();
        for slot in slots.iter() {
            let expired = slot.load().as_ref().is_some_and(|entry| {
                let last_access = entry.last_access_secs.load(Ordering::Relaxed);
                now_secs.saturating_sub(last_access) >= POLICY_VIEW_TTL_SECS
            });
            if expired {
                slot.store(None);
            }
        }
    }
}

#[cfg(test)]
impl PolicyViewCache {
    pub(super) fn len(&self) -> usize {
        self.slots.get().map_or(0, |slots| {
            slots.iter().filter(|s| s.load().is_some()).count()
        })
    }

    pub(super) fn contains(&self, policy: &LbPolicy) -> bool {
        self.slots
            .get()
            .is_some_and(|slots| slots[policy_slot_index(*policy)].load().is_some())
    }

    pub(super) fn rewind_created_at(&mut self, ago: std::time::Duration) {
        self.created_at = Instant::now()
            .checked_sub(ago)
            .expect("测试单调时钟回拨应成功");
    }

    pub(super) fn set_last_access_secs(&self, policy: LbPolicy, secs: u64) {
        if let Some(slots) = self.slots.get()
            && let Some(entry) = slots[policy_slot_index(policy)].load().as_ref()
        {
            entry.last_access_secs.store(secs, Ordering::Relaxed);
        }
    }
}
