//! 控制面协调器：统一承载控制面并发状态、乐观提交原语与代际更新编排。
//!
//! # 设计原理（Why）
//! 原先 `Gateway` 同时承担数据面门面与控制面协调职责，锁、发现同步视图与待重试脏维度
//! 横向散落在多个模块中，导致全量配置应用、增量事件应用与发现路由重建各自维护一套
//! “锁外编译 + 锁内核对基础快照 + 冲突重试”协议。本模块将全部控制面可变协调状态
//! 收口到 [`ControlPlaneCoordinator`]，并通过 [`ControlPlaneCoordinator::commit_if_base_current`]
//! 暴露唯一乐观提交原语，使三类更新流程共享同一套锁边界、快照指针校验与结果分类语义；
//! 数据面 [`ProxyEngine`](super::ProxyEngine) 仍只持有只读代际句柄，不受控制面状态影响。
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use galax_common::ConfigApplyFailure;
use galax_config::{ChangeMask, DiscoveryDiff};
use galax_model::{DiscoveryConfig, ServiceName};
use tokio::sync::MutexGuard;

use super::apply_status::{ApplyStatusHistory, ApplyStatusTracker};
use super::{Gateway, GatewayGeneration, GenerationPatch, build_dynamic_routes};

mod apply;
mod discovery;
mod plan;

pub(crate) use plan::RebuildPlan;

/// 控制面乐观更新的最大尝试次数（含首次编译）。
///
/// 编译在状态锁外执行；若提交时发现基础快照或待重试脏维度被并发更新，
/// 丢弃本次编译结果并基于最新快照重编译，达到上限后交由兜底对账收敛。
pub(crate) const MAX_OPTIMISTIC_ATTEMPTS: usize = 3;

/// 锁内提交尝试结果。
pub(crate) enum LockedCommitOutcome<T> {
    /// 已成功发布新代际并返回业务结果。
    Committed(T),
    /// 事件已过时（晚到/重复修订号），应终止本次应用。
    Stale,
    /// 基础快照或待重试维度已被并发更新，应基于最新代际重新编译。
    Conflict,
}

/// 控制面协调状态（仅由后台控制面与管理端使用，彻底隔离于数据面热路径）。
///
/// # 设计原理（Why）
/// - 全部字段由 `Arc<ControlPlaneCoordinator>` 跨 `Gateway` 克隆共享，内部直接持有
///   同步/异步锁，不再额外包裹 `Arc<Mutex<_>>`，避免多层指针与锁归属不清；
/// - 脏维度掩码、发现同步视图与构建失败计数仅通过方法读写，确保“置位/清除脏维度”
///   与“提交校验”始终在同一协调器内完成，防止跨文件手工状态机漂移；
/// - `state_mutex` 保护唯一写通道（配置、超时、发现集合与路由快照提交），
///   `discovery_write_lock` 独立保护发现源对账，二者职责边界清晰且不得嵌套持有。
pub(crate) struct ControlPlaneCoordinator {
    discovered_services: ArcSwap<HashSet<ServiceName>>,
    synced_discovery_sources: parking_lot::Mutex<HashMap<String, DiscoveryConfig>>,
    /// 控制面唯一写通道：所有配置、超时、发现集合与路由快照变更均由此锁串行化。
    state_mutex: tokio::sync::Mutex<()>,
    /// 发现源对账独立串行锁：避免旧批次在锁外删除新批次刚加入的源。
    discovery_write_lock: tokio::sync::Mutex<()>,
    rebuild_fail_count: AtomicU64,
    default_cert_paths: Option<(String, String)>,
    /// 热更新失败时累积待重试的脏维度掩码，防止 Store 基线推进导致永久状态漂移。
    pending_dirty_mask: parking_lot::Mutex<ChangeMask>,
    /// 动态配置发布历史与最近失败原因（供节点生效状态接口查询）。
    apply_status: ApplyStatusTracker,
}

impl ControlPlaneCoordinator {
    /// 创建空协调器状态。
    pub(crate) fn new(default_cert_paths: Option<(String, String)>) -> Self {
        Self {
            discovered_services: ArcSwap::new(Arc::new(HashSet::new())),
            synced_discovery_sources: parking_lot::Mutex::new(HashMap::new()),
            state_mutex: tokio::sync::Mutex::new(()),
            discovery_write_lock: tokio::sync::Mutex::new(()),
            rebuild_fail_count: AtomicU64::new(0),
            default_cert_paths,
            pending_dirty_mask: parking_lot::Mutex::new(ChangeMask::default()),
            apply_status: ApplyStatusTracker::default(),
        }
    }

    /// 读取发布历史快照（供 [`Gateway::config_apply_status`] 拼装状态）。
    pub(crate) fn apply_status_snapshot(&self) -> ApplyStatusHistory {
        self.apply_status.snapshot()
    }

    /// 标记一次发布尝试开始（进入 Publishing 状态）。
    pub(crate) fn begin_apply_attempt(&self, revision: u64) {
        self.apply_status.begin_attempt(revision);
    }

    /// 放弃本次发布尝试并恢复尝试前状态。
    pub(crate) fn abort_apply_attempt(&self) {
        self.apply_status.abort_attempt();
    }

    /// 记录代际提交成功（推进最近成功修订号与代际编号，状态待收尾落定）。
    pub(crate) fn record_commit_success(&self, revision: u64, generation: u64) {
        self.apply_status
            .record_commit_success(revision, generation);
    }

    /// 收尾落定本次提交：根据发现源同步结果与待收敛脏维度进入 Applied 或 Pending。
    pub(crate) fn finalize_apply_attempt(
        &self,
        discovery_failure: Option<ConfigApplyFailure>,
        has_pending_dirty: bool,
    ) {
        self.apply_status
            .finalize_attempt(discovery_failure, has_pending_dirty);
    }

    /// 记录一次配置发布失败（保存结构化失败原因，保留上一成功代际信息）。
    pub(crate) fn record_apply_failure(&self, failure: ConfigApplyFailure) {
        self.apply_status.record_failure(failure);
    }

    /// 仅推进修订号不重建代际时更新成功发布信息。
    pub(crate) fn record_revision_advanced(&self, revision: u64, generation: u64) {
        self.apply_status
            .record_revision_advanced(revision, generation);
    }

    /// 返回默认证书路径副本，供阻塞编译任务持有。
    pub(crate) fn default_cert_paths(&self) -> Option<(String, String)> {
        self.default_cert_paths.clone()
    }

    /// 返回当前已发现服务集合快照。
    pub(crate) fn discovered_services(&self) -> Arc<HashSet<ServiceName>> {
        self.discovered_services.load_full()
    }

    /// 在持 `state_mutex` 时原子替换已发现服务集合。
    pub(crate) fn store_discovered_services(&self, services: Arc<HashSet<ServiceName>>) {
        self.discovered_services.store(services);
    }

    /// 记录某个发现源已完成构建并与最新配置对齐。
    pub(crate) fn mark_discovery_source_synced(&self, id: &str, source: &DiscoveryConfig) {
        self.synced_discovery_sources
            .lock()
            .insert(id.to_string(), source.clone());
    }

    /// 移除指定发现源的已同步记录。
    pub(crate) fn forget_discovery_source(&self, id: &str) {
        self.synced_discovery_sources.lock().remove(id);
    }

    /// 判断指定发现源配置是否已完成同步。
    pub(crate) fn is_discovery_source_synced(&self, source: &DiscoveryConfig) -> bool {
        self.synced_discovery_sources.lock().get(source.id()) == Some(source)
    }

    /// 读取当前待重试脏维度掩码。
    pub(crate) fn pending_dirty_mask(&self) -> ChangeMask {
        *self.pending_dirty_mask.lock()
    }

    /// 是否存在任意等待重试的脏维度。
    pub(crate) fn has_pending_dirty(&self) -> bool {
        !self.pending_dirty_mask.lock().is_empty()
    }

    /// 合并登记待重试脏维度。
    pub(crate) fn mark_pending_dirty(&self, mask: ChangeMask) {
        *self.pending_dirty_mask.lock() |= mask;
    }

    /// 覆盖设置待重试脏维度（供提交阶段按发现同步需求重置）。
    pub(crate) fn set_pending_dirty(&self, mask: ChangeMask) {
        *self.pending_dirty_mask.lock() = mask;
    }

    /// 根据发现源同步结果更新 `DISCOVERY` 脏位。
    pub(crate) fn finalize_discovery_dirty(&self, discovery_ok: bool) {
        let mut dirty = self.pending_dirty_mask.lock();
        if discovery_ok {
            dirty.remove(ChangeMask::DISCOVERY);
        } else {
            *dirty |= ChangeMask::DISCOVERY;
        }
    }

    /// 提交后按是否需要全量发现同步与增量发现事件重置脏维度。
    pub(crate) fn update_pending_discovery(
        &self,
        needs_full_discovery_sync: bool,
        discovery: &DiscoveryDiff,
    ) {
        let mut dirty = self.pending_dirty_mask.lock();
        if needs_full_discovery_sync || !discovery.is_empty() {
            *dirty = ChangeMask::DISCOVERY;
        } else {
            *dirty = ChangeMask::EMPTY;
        }
    }

    /// 记录一次控制面构建失败并返回递增前的累计值。
    pub(crate) fn record_rebuild_failure(&self) -> u64 {
        self.rebuild_fail_count.fetch_add(1, Ordering::Relaxed)
    }

    /// 读取控制面构建累计失败次数。
    pub(crate) fn rebuild_fail_count(&self) -> u64 {
        self.rebuild_fail_count.load(Ordering::Relaxed)
    }

    /// 获取控制面状态写锁（异步阻塞等待）。
    pub(crate) async fn lock_state(&self) -> MutexGuard<'_, ()> {
        self.state_mutex.lock().await
    }

    /// 尝试无阻塞获取控制面状态写锁。
    pub(crate) fn try_lock_state(&self) -> Option<MutexGuard<'_, ()>> {
        self.state_mutex.try_lock().ok()
    }

    /// 获取发现源同步串行锁。
    pub(crate) async fn lock_discovery_sync(&self) -> MutexGuard<'_, ()> {
        self.discovery_write_lock.lock().await
    }

    /// 乐观并发提交原语：在 `state_mutex` 内复核基础快照仍为当前代际后执行提交闭包。
    ///
    /// # 设计原理（Why）
    /// 全量配置应用、增量事件应用与发现路由重建共享“锁外编译 + 锁内核对基础快照 +
    /// 冲突重试”协议。本原语统一保护状态写锁与 `Arc::ptr_eq` 基础快照校验，并通过
    /// [`LockedCommitOutcome`] 统一提交/判旧/冲突三种结果，调用方只需在闭包内完成
    /// 自身业务复核与原子发布，避免多处手写并发协议出现锁范围或重试语义漂移。
    pub(crate) async fn commit_if_base_current<T, F>(
        &self,
        state: &Arc<ArcSwap<GatewayGeneration>>,
        base: &Arc<GatewayGeneration>,
        commit: F,
    ) -> LockedCommitOutcome<T>
    where
        F: FnOnce(&Arc<GatewayGeneration>) -> LockedCommitOutcome<T>,
    {
        let _guard = self.state_mutex.lock().await;
        let current = state.load_full();
        if !Arc::ptr_eq(&current, base) {
            return LockedCommitOutcome::Conflict;
        }
        commit(&current)
    }
}

impl Gateway {
    /// 记录一次控制面构建失败并按统一口径输出错误日志与指标。
    fn handle_rebuild_failure(&self, context: &str, err: &dyn std::fmt::Display) {
        let prev = self.control.record_rebuild_failure();
        self.engine.resources.metrics.config_rebuild_failures.inc();
        log::error!(
            "应用{}失败:重建 RouteRegistry 失败,保留旧状态(累计失败 {} -> {}): {}",
            context,
            prev,
            prev + 1,
            err
        );
    }

    /// 在没有数据面重建的情况下推进已应用本地修订号。
    ///
    /// 管理面用户变更不改变代理运行态，但配置仓库的权威版本已经前进。仅更新序号可以
    /// 让多实例状态视图保持准确，同时避免无关的路由或插件重编译。
    fn advance_applied_local_revision(&self, local_revision: u64, current_local_revision: u64) {
        if local_revision == 0 || local_revision <= current_local_revision {
            return;
        }
        self.engine.state.rcu(|state| {
            Arc::new(
                state.derive(GenerationPatch::new().with_applied_local_revision(local_revision)),
            )
        });
        let updated = self.engine.state.load();
        self.control
            .record_revision_advanced(local_revision, updated.generation_id());
        self.engine
            .resources
            .metrics
            .set_applied_local_revision(local_revision);
    }

    /// 原子更新当前代际活跃路由集合并淘汰已删除路由的指标条目。
    ///
    /// 指标条目仅在实际写入时惰性登记；store 在同一把锁内校验活跃集合与登记条目，
    /// 既不为未命中路由提前分配内存，也防止旧代际在途请求在淘汰后将已删路由重新插回全局表。
    pub(super) fn refresh_route_metrics_liveness(&self, generation: &GatewayGeneration) {
        let registry = generation.route_registry();
        let dynamic_routes = generation.dynamic_routes();
        let mut active = HashSet::with_capacity(registry.route_count() + dynamic_routes.len());
        for (route_id, _) in registry.iter_entries() {
            active.insert(Arc::clone(route_id));
        }
        for entry in dynamic_routes.values() {
            active.insert(Arc::clone(&entry.route.id));
        }
        self.engine.resources.metrics.retain_route_ids(active);
    }

    /// 标记代际提交成功并输出统一的就绪、路由计数与成功日志。
    fn handle_rebuild_success(
        &self,
        merged_count: usize,
        base_routes_count: usize,
        discovered_count: usize,
    ) {
        self.mark_ready();
        self.engine
            .resources
            .metrics
            .routes_count
            .set(merged_count as i64);
        log::info!(
            "配置热更新成功:路由总数 {}，base 显式 {} 条, 自动发现服务共 {} 个, 实际生成兜底路由 {} 条",
            merged_count,
            base_routes_count,
            discovered_count,
            merged_count.saturating_sub(base_routes_count)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Gateway;
    use galax_model::{RuntimeConfig, TimeoutConfig};

    #[tokio::test]
    async fn commit_primitive_rejects_stale_base_and_commits_current() {
        let gateway = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
            .expect("构造网关");
        let base = gateway.engine.state.load_full();
        let committed = gateway
            .control
            .commit_if_base_current(&gateway.engine.state, &base, |current| {
                assert!(Arc::ptr_eq(current, &base));
                LockedCommitOutcome::Committed(7u32)
            })
            .await;
        assert!(matches!(committed, LockedCommitOutcome::Committed(7)));

        let stale = gateway.engine.state.load_full();
        let next = stale.derive(GenerationPatch::new());
        gateway.engine.state.store(Arc::new(next));
        let conflicted = gateway
            .control
            .commit_if_base_current(&gateway.engine.state, &stale, |_| {
                LockedCommitOutcome::Committed(())
            })
            .await;
        assert!(matches!(conflicted, LockedCommitOutcome::Conflict));
    }

    #[test]
    fn pending_dirty_mask_transitions_are_encapsulated() {
        let coordinator = ControlPlaneCoordinator::new(None);
        assert!(!coordinator.has_pending_dirty());
        coordinator.mark_pending_dirty(ChangeMask::ROUTES);
        assert!(
            coordinator
                .pending_dirty_mask()
                .contains(ChangeMask::ROUTES)
        );
        coordinator.set_pending_dirty(ChangeMask::DISCOVERY);
        coordinator.finalize_discovery_dirty(false);
        assert!(
            coordinator
                .pending_dirty_mask()
                .contains(ChangeMask::DISCOVERY)
        );
        coordinator.finalize_discovery_dirty(true);
        assert!(coordinator.pending_dirty_mask().is_empty());

        coordinator.update_pending_discovery(false, &DiscoveryDiff::default());
        assert!(coordinator.pending_dirty_mask().is_empty());
        coordinator.update_pending_discovery(true, &DiscoveryDiff::default());
        assert_eq!(coordinator.pending_dirty_mask(), ChangeMask::DISCOVERY);
    }
}
