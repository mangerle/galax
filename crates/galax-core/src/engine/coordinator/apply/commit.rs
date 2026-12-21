//! 配置应用锁内提交与代际原子发布。
//!
//! 统一封装 `state_mutex` 保护下的修订号/脏维度复核、代际派生、LB 策略同步、
//! 插件暂存集提交与未用服务回收，供全量/增量路径共用同一提交语义。

use std::sync::Arc;

use galax_config::ChangeMask;
use galax_model::RuntimeConfig;

use super::super::super::{
    CompiledGeneration, Gateway, GatewayGeneration, GenerationPatch, PluginCacheGcPlan,
};
use super::super::LockedCommitOutcome;
use super::super::plan::{LbConfigMaps, extract_lb_configs, local_revision_is_stale};
use super::prepare::{ApplyMode, PreparedApply};

/// 持 `state_mutex` 的代际提交参数（收敛多参列表）。
pub(super) struct CommitGenerationParams<'a> {
    pub(super) base: &'a GatewayGeneration,
    pub(super) compiled: CompiledGeneration,
    pub(super) lb_configs: Option<LbConfigMaps>,
    pub(super) applied_revision: u64,
    pub(super) config: &'a RuntimeConfig,
}

/// 配置应用提交成功后的收尾结果。
pub(super) struct ApplyCommitResult {
    pub(super) merged_count: usize,
    pub(super) needs_full_discovery_sync: bool,
}

impl Gateway {
    /// 尝试在 `state_mutex` 内复核修订号/脏维度并原子提交新代际。
    ///
    /// 返回 [`LockedCommitOutcome::Stale`] 表示事件已过时；返回
    /// [`LockedCommitOutcome::Conflict`] 表示基础快照被并发替换或脏维度已变化，
    /// 调用方应基于最新快照重新准备并编译。
    pub(super) async fn try_commit_apply(
        &self,
        prepared: &PreparedApply,
        compiled: CompiledGeneration,
    ) -> LockedCommitOutcome<ApplyCommitResult> {
        self.control
            .commit_if_base_current(&self.engine.state, &prepared.prev, |current| {
                self.commit_apply_locked(prepared, current, compiled)
            })
            .await
    }

    /// 锁内执行单次配置应用提交：先复核修订号/脏维度，再派生代际并原子发布。
    fn commit_apply_locked(
        &self,
        prepared: &PreparedApply,
        current: &GatewayGeneration,
        compiled: CompiledGeneration,
    ) -> LockedCommitOutcome<ApplyCommitResult> {
        if let Err(outcome) = self.verify_apply_commit_preconditions(prepared, current) {
            return outcome;
        }
        let current_revision = current.applied_local_revision();
        let lb_configs = match prepared.mode {
            ApplyMode::Full => Some(extract_lb_configs(&prepared.config)),
            ApplyMode::Incremental => prepared
                .plan
                .need_lb
                .then(|| extract_lb_configs(&prepared.config)),
        };
        let merged_count = self.commit_generation_locked(CommitGenerationParams {
            base: current,
            compiled,
            lb_configs,
            applied_revision: current_revision.max(prepared.local_revision),
            config: prepared.config.as_ref(),
        });
        let needs_full_discovery_sync = match prepared.mode {
            ApplyMode::Full => true,
            ApplyMode::Incremental => {
                prepared.is_full_reload
                    || (prepared.effective_mask.contains(ChangeMask::DISCOVERY)
                        && prepared.discovery.is_empty())
            }
        };
        match prepared.mode {
            ApplyMode::Full => self.control.set_pending_dirty(ChangeMask::DISCOVERY),
            ApplyMode::Incremental => self
                .control
                .update_pending_discovery(needs_full_discovery_sync, &prepared.discovery),
        }
        LockedCommitOutcome::Committed(ApplyCommitResult {
            merged_count,
            needs_full_discovery_sync,
        })
    }

    /// 复核锁内修订号、待重试脏维度与有效掩码是否仍与准备阶段一致。
    fn verify_apply_commit_preconditions(
        &self,
        prepared: &PreparedApply,
        current: &GatewayGeneration,
    ) -> Result<(), LockedCommitOutcome<ApplyCommitResult>> {
        let current_revision = current.applied_local_revision();
        let pending_dirty = self.control.pending_dirty_mask();
        match prepared.mode {
            ApplyMode::Full => {
                if prepared.local_revision != 0 && prepared.local_revision < current_revision {
                    log::debug!(
                        "忽略晚到的全量配置快照 [local_revision={}，current={}]",
                        prepared.local_revision,
                        current_revision
                    );
                    return Err(LockedCommitOutcome::Stale);
                }
            }
            ApplyMode::Incremental => {
                if local_revision_is_stale(prepared.local_revision, current_revision, pending_dirty)
                {
                    log::debug!(
                        "忽略晚到或重复的增量配置事件 [local_revision={}，current={}]",
                        prepared.local_revision,
                        current_revision
                    );
                    return Err(LockedCommitOutcome::Stale);
                }
                let effective_mask_now = prepared.mask | pending_dirty;
                if effective_mask_now != prepared.effective_mask {
                    self.control
                        .mark_pending_dirty(prepared.effective_mask | effective_mask_now);
                    return Err(LockedCommitOutcome::Conflict);
                }
            }
        }
        Ok(())
    }

    /// 在持 `state_mutex` 的前提下原子发布新代际快照，并同步 LB 策略、提交插件暂存集、回收未用服务与孤儿插件。
    fn commit_generation_locked(&self, params: CommitGenerationParams<'_>) -> usize {
        let CommitGenerationParams {
            base,
            compiled,
            lb_configs,
            applied_revision,
            config,
        } = params;
        let CompiledGeneration {
            patch,
            staged_plugins,
            plugin_gc,
        } = compiled;
        let new_state = base.derive(patch.with_applied_local_revision(applied_revision));
        let merged_count =
            new_state.route_registry().route_count() + new_state.dynamic_routes().len();
        if let Some((policies, health_checks)) = lb_configs {
            let lb_registry = new_state.runtime().lb_registry.clone();
            lb_registry.apply_policies(policies);
            lb_registry.apply_health_check_configs(health_checks);
        }
        let routes_changed = !Arc::ptr_eq(base.route_registry(), new_state.route_registry())
            || !Arc::ptr_eq(base.dynamic_routes(), new_state.dynamic_routes());
        let new_state = Arc::new(new_state);
        new_state
            .runtime()
            .plugin_instance_cache
            .commit_staged(staged_plugins);
        self.engine
            .resources
            .metrics
            .set_applied_local_revision(new_state.applied_local_revision());
        self.engine.state.store(new_state.clone());
        if !Arc::ptr_eq(base.l4_snapshot(), new_state.l4_snapshot()) {
            self.engine
                .l4_snapshot
                .store(Arc::clone(new_state.l4_snapshot()));
        }
        if !Arc::ptr_eq(base.acme_challenges(), new_state.acme_challenges()) {
            self.engine
                .acme_challenges
                .store(Arc::clone(new_state.acme_challenges()));
        }
        if routes_changed {
            self.refresh_route_metrics_liveness(&new_state);
        }
        self.control.record_commit_success(
            new_state.applied_local_revision(),
            new_state.generation_id(),
        );
        let discovered = self.control.discovered_services();
        let route_lb_services = new_state.route_lb_services();
        let l4_snapshot = new_state.l4_snapshot();
        self.engine.lb_registry().gc_unused_where(|service| {
            route_lb_services.contains(service)
                || l4_snapshot.contains_lb_service(service)
                || discovered.contains(service)
        });
        if !matches!(plugin_gc, PluginCacheGcPlan::None) {
            new_state
                .runtime()
                .plugin_instance_cache
                .cleanup_by_plan(plugin_gc, config);
        }
        merged_count
    }

    /// 更新 MCP 服务的工具表，返回是否真正生效。
    ///
    /// 返回 `false` 表示本轮被跳过（拿不到状态锁）或服务已不存在——
    /// 调用方（MCP 刷新任务）据此不记录完成时间戳，让下轮 tick 立即重试。
    pub(crate) fn update_mcp_service_tools(
        &self,
        service_id: &str,
        expectation: &crate::control::mcp::McpRefreshExpectation,
        pairs: Vec<galax_mcp::openapi::ParsedToolPair>,
    ) -> bool {
        let Some(_guard) = self.control.try_lock_state() else {
            log::warn!(
                "MCP 服务 [{}] 工具表更新被跳过:网关状态更新进行中",
                service_id
            );
            return false;
        };
        // 在状态写锁内基于最新控制面配置二次校验，避免锁外校验后配置热更新完成，
        // 旧 URL/过滤规则解析出的工具表覆盖新配置对应的工具集合。
        let current_meta = self.engine.state.load().control_meta().clone();
        let still_matches = current_meta
            .mcp_services
            .iter()
            .find(|service| service.id == service_id)
            .is_some_and(|service| expectation.matches_service(service));
        if !still_matches {
            log::info!(
                "MCP 服务 [{}] 的 OpenAPI 配置已变更，锁内复核后丢弃旧工具表",
                service_id
            );
            return false;
        }
        let mut updated = false;
        self.engine.state.rcu(|current| {
            let Some(mcp) = current.mcp().update_tools(service_id, pairs.clone()) else {
                return current.clone();
            };
            updated = true;
            Arc::new(current.derive(GenerationPatch::new().with_mcp(mcp)))
        });
        updated
    }
}
