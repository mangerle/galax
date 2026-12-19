//! 多代际策略视图缓存：隔离旧运行代际的固定策略选择器视图与 TTL 淘汰逻辑。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use dashmap::DashMap;
use galax_model::LbPolicy;

use crate::compiled::CompiledBackendSet;

/// 非当前基准策略视图的空闲驱逐 TTL（秒）。
///
/// 旧运行代际在配置切换后通常在数秒至数分钟内排空，超过该空闲窗口未再被访问的
/// 历史策略视图将在下次快照刷新时自动驱逐，避免长跑后持续重编已淘汰策略视图。
pub(super) const POLICY_VIEW_TTL_SECS: u64 = 300;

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
/// 策略切换后旧代际在途请求仍需按旧策略选点。本缓存将“代际号 + TTL 驱逐 + 条目读写”
/// 从 [`super::ServiceLoadBalancer`] 主结构中抽离：新鲜命中路径无锁读取，未命中由调用方
/// 在写锁下完成二次校验与编译，避免旧节点集合编译结果覆盖刷新后的新视图。抽取后
/// `ServiceLoadBalancer` 只关注主快照发布与健康状态编排。
pub(super) struct PolicyViewCache {
    created_at: Instant,
    views: DashMap<LbPolicy, PolicyViewEntry>,
    /// 健康节点快照代际，每次发布新编译快照递增，驱动策略视图按需惰性刷新。
    generation: AtomicU64,
}

impl PolicyViewCache {
    pub(super) fn new() -> Self {
        Self {
            created_at: Instant::now(),
            views: DashMap::new(),
            generation: AtomicU64::new(0),
        }
    }

    #[inline]
    fn elapsed_secs(&self) -> u64 {
        self.created_at.elapsed().as_secs()
    }

    /// 读取当前代际下仍新鲜的非基准策略视图，并刷新其访问时间。
    pub(super) fn get_current(&self, policy: LbPolicy) -> Option<Arc<CompiledBackendSet>> {
        let generation = self.generation.load(Ordering::Acquire);
        let entry = self.views.get(&policy)?;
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
        self.views.insert(
            policy,
            PolicyViewEntry {
                view,
                last_access_secs: AtomicU64::new(self.elapsed_secs()),
                generation: self.generation.load(Ordering::Acquire),
            },
        );
    }

    /// 移除指定策略的视图缓存（例如策略已升级为基准策略，不再保留重复副本）。
    pub(super) fn remove(&self, policy: LbPolicy) {
        self.views.remove(&policy);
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
        let now_secs = self.elapsed_secs();
        let mut expired = Vec::new();
        for entry in self.views.iter() {
            let last_access = entry.value().last_access_secs.load(Ordering::Relaxed);
            if now_secs.saturating_sub(last_access) >= POLICY_VIEW_TTL_SECS {
                expired.push(*entry.key());
            }
        }
        for policy in expired {
            self.views.remove(&policy);
        }
    }
}

#[cfg(test)]
impl PolicyViewCache {
    pub(super) fn len(&self) -> usize {
        self.views.len()
    }

    pub(super) fn contains(&self, policy: &LbPolicy) -> bool {
        self.views.contains_key(policy)
    }

    pub(super) fn rewind_created_at(&mut self, ago: std::time::Duration) {
        self.created_at = Instant::now()
            .checked_sub(ago)
            .expect("测试单调时钟回拨应成功");
    }

    pub(super) fn set_last_access_secs(&self, policy: LbPolicy, secs: u64) {
        if let Some(entry) = self.views.get(&policy) {
            entry.last_access_secs.store(secs, Ordering::Relaxed);
        }
    }
}
