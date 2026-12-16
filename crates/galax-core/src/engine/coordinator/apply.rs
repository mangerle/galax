//! 配置应用与运行快照提交。
//!
//! 按“不可变输入编译 -> `state_mutex` 下核对版本与原子切换 -> 锁外发现对账与指标收尾”三步流式编排，
//! 避免编译期阻塞控制面写锁，同时消除冗余中间参数对象传递。

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use galax_config::{ChangeMask, DiscoveryDiff};
use galax_model::{RuntimeConfig, ServiceName};

use super::super::{
    CompiledGeneration, Gateway, GatewayGeneration, GenerationPatch, PrefetchedOpenapi,
    SelectiveRebuildParams, collect_active_plugin_keys, try_rebuild_state_selective,
};
use super::collect_active_lb_services;
use super::plan::{
    IncrementalApplyCtx, LbConfigMaps, RebuildPlan, extract_lb_configs, local_revision_is_stale,
    should_prefetch_mcp, update_pending_discovery_mask,
};

/// 全量配置编译最大重试次数。
///
/// 编译在状态锁外执行；若编译期间运行快照发生变化，则丢弃旧结果并基于新快照重编译。
const MAX_FULL_COMPILE_ATTEMPTS: usize = 3;

/// 持 `state_mutex` 的代际提交参数（收敛多参列表）。
struct CommitGenerationParams<'a> {
    base: &'a GatewayGeneration,
    compiled: CompiledGeneration,
    lb_configs: Option<LbConfigMaps>,
    applied_revision: u64,
    cleanup_plugins: bool,
    config: &'a RuntimeConfig,
}

/// 增量配置原子提交结果。
enum IncrementalCommitOutcome {
    /// 已成功发布新代际快照。
    Committed {
        merged_count: usize,
        needs_full_discovery_sync: bool,
    },
    /// 当前事件已过时，直接忽略。
    Stale,
    /// 编译期间运行态快照或待重试维度发生变化，需基于最新快照重编译。
    ConflictRetry,
}

impl Gateway {
    /// 在阻塞线程池中基于不可变配置与前置代际编译新运行快照。
    async fn compile_selective_state(
        &self,
        config: Arc<RuntimeConfig>,
        discovered: Arc<HashSet<ServiceName>>,
        prev: Arc<GatewayGeneration>,
        plan: RebuildPlan,
        prefetched: Arc<PrefetchedOpenapi>,
    ) -> anyhow::Result<CompiledGeneration> {
        let default_paths = self.control.default_cert_paths.clone();
        let instance_cache = prev.runtime().plugin_instance_cache.clone();
        let lb_registry = prev.runtime().lb_registry.clone();
        tokio::task::spawn_blocking(move || {
            let default_paths = default_paths
                .as_ref()
                .map(|(cert, key)| (cert.as_str(), key.as_str()));
            try_rebuild_state_selective(SelectiveRebuildParams {
                base_config: config,
                discovered: &discovered,
                default_cert_paths: default_paths,
                prev: &prev,
                need_route: plan.need_route,
                need_lb: plan.need_lb,
                need_tls: plan.need_tls,
                need_mcp: plan.need_mcp,
                global_plugins_unchanged: plan.global_plugins_unchanged,
                prefetched: &prefetched,
                instance_cache: &instance_cache,
                global_timeouts: prev.global_timeouts(),
                lb_registry: &lb_registry,
            })
        })
        .await
        .map_err(|error| anyhow::anyhow!("重建 state 任务 join 失败: {error}"))?
    }

    /// 更新 MCP 服务的工具表,返回是否真正生效。
    ///
    /// 返回 `false` 表示本轮被跳过(拿不到 `state_mutex`)或服务已不存在——
    /// 调用方(MCP 刷新任务)据此**不记录完成时间戳**,让下轮 tick 立即重试。
    pub(crate) fn update_mcp_service_tools(
        &self,
        service_id: &str,
        pairs: Vec<galax_mcp::openapi::ParsedToolPair>,
    ) -> bool {
        let Ok(_guard) = self.control.state_mutex.try_lock() else {
            log::warn!(
                "MCP 服务 [{}] 工具表更新被跳过:网关状态更新进行中",
                service_id
            );
            return false;
        };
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

    pub(crate) async fn apply_dynamic(
        &self,
        config: Arc<RuntimeConfig>,
        local_revision: u64,
    ) -> Result<()> {
        let initial_local_revision = self.applied_local_revision();
        if local_revision != 0 && local_revision < initial_local_revision {
            log::debug!(
                "忽略晚到的全量配置快照 [local_revision={}，current={}]",
                local_revision,
                initial_local_revision
            );
            return Ok(());
        }
        let prefetched = Arc::new(galax_mcp::openapi::prefetch_openapi(&config).await);
        let base_routes_count = config.routes.len();
        let lb_configs = extract_lb_configs(&config);
        for _ in 0..MAX_FULL_COMPILE_ATTEMPTS {
            let prev = self.engine.state.load_full();
            if local_revision != 0 && local_revision < prev.applied_local_revision() {
                return Ok(());
            }
            let discovered = self.control.discovered_services.load_full();
            let compile_base = prev.clone();
            let new_state = match self
                .compile_selective_state(
                    config.clone(),
                    discovered.clone(),
                    prev,
                    RebuildPlan::full(),
                    prefetched.clone(),
                )
                .await
            {
                Ok(state) => state,
                Err(error) => {
                    *self.control.pending_dirty_mask.lock() |= ChangeMask::FULL_RELOAD;
                    self.handle_rebuild_failure("动态配置", &error);
                    return Err(error);
                }
            };

            let _guard = self.control.state_mutex.lock().await;
            let current_local_revision = self.applied_local_revision();
            if local_revision != 0 && local_revision < current_local_revision {
                return Ok(());
            }
            if !Arc::ptr_eq(&self.engine.state.load_full(), &compile_base) {
                drop(_guard);
                continue;
            }
            let merged_count = self.commit_generation_under_lock(CommitGenerationParams {
                base: &compile_base,
                compiled: new_state,
                lb_configs: Some(lb_configs.clone()),
                applied_revision: current_local_revision.max(local_revision),
                cleanup_plugins: true,
                config: &config,
            });
            *self.control.pending_dirty_mask.lock() = ChangeMask::DISCOVERY;
            drop(_guard);

            let discovery_ok = self.sync_discovery_sources().await;
            self.finalize_discovery_dirty_mask(discovery_ok);
            self.handle_rebuild_success(merged_count, base_routes_count, discovered.len());
            return Ok(());
        }

        *self.control.pending_dirty_mask.lock() |= ChangeMask::FULL_RELOAD;
        let error = anyhow::anyhow!(
            "全量配置编译连续 {} 次遇到并发状态变化",
            MAX_FULL_COMPILE_ATTEMPTS
        );
        self.handle_rebuild_failure("动态配置", &error);
        Err(error)
    }

    /// 按 [`ChangeMask`] 细粒度增量应用配置变更（零深拷贝消费 `Arc<RuntimeConfig>`）。
    ///
    /// 若锁外乐观编译期间运行态快照或待重试维度被并发更新，则在本地最多重试 3 次，
    /// 避免直接丢弃结果并空等控制面 5 秒兜底对账。
    pub(crate) async fn apply_config_events(
        &self,
        config_arc: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: &DiscoveryDiff,
        local_revision: u64,
    ) {
        const MAX_CONFLICT_RETRIES: usize = 3;

        for attempt in 0..=MAX_CONFLICT_RETRIES {
            let Some((ctx, prefetched)) = self
                .prepare_incremental_ctx(
                    config_arc.clone(),
                    mask,
                    discovery.clone(),
                    local_revision,
                )
                .await
            else {
                return;
            };

            let new_state = match self
                .compile_selective_state(
                    ctx.config.clone(),
                    ctx.discovered.clone(),
                    ctx.prev.clone(),
                    ctx.plan,
                    Arc::new(prefetched),
                )
                .await
            {
                Ok(state) => state,
                Err(error) => {
                    *self.control.pending_dirty_mask.lock() |= ctx.effective_mask;
                    self.handle_rebuild_failure("动态配置(增量)", &error);
                    return;
                }
            };

            match self.commit_incremental_ctx(&ctx, new_state).await {
                IncrementalCommitOutcome::Committed {
                    merged_count,
                    needs_full_discovery_sync,
                } => {
                    self.finish_incremental_ctx(ctx, merged_count, needs_full_discovery_sync)
                        .await;
                    return;
                }
                IncrementalCommitOutcome::Stale => return,
                IncrementalCommitOutcome::ConflictRetry => {
                    if attempt < MAX_CONFLICT_RETRIES {
                        log::debug!(
                            "增量配置提交发生并发快照冲突，立即执行第 {}/{} 次局部重试",
                            attempt + 1,
                            MAX_CONFLICT_RETRIES
                        );
                    } else {
                        log::warn!(
                            "增量配置连续 {} 次并发冲突仍未提交，已保留 pending_dirty_mask 交由兜底对账收敛",
                            MAX_CONFLICT_RETRIES
                        );
                    }
                }
            }
        }
    }

    /// 步骤 1：校验修订号、预取远程 OpenAPI 并推导 [`RebuildPlan`]。
    async fn prepare_incremental_ctx(
        &self,
        config: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: DiscoveryDiff,
        local_revision: u64,
    ) -> Option<(IncrementalApplyCtx, PrefetchedOpenapi)> {
        let current_local_revision = self.applied_local_revision();
        let pending = *self.control.pending_dirty_mask.lock();
        if local_revision_is_stale(local_revision, current_local_revision, pending) {
            log::debug!(
                "忽略晚到或重复的增量配置事件 [local_revision={}，current={}]",
                local_revision,
                current_local_revision
            );
            return None;
        }
        let effective_before = mask | pending;
        let prefetch_mcp = should_prefetch_mcp(&config, effective_before);
        let prefetched = if prefetch_mcp {
            galax_mcp::openapi::prefetch_openapi(&config).await
        } else {
            PrefetchedOpenapi::new()
        };

        let prev = self.engine.state.load_full();
        if local_revision != 0 && local_revision < prev.applied_local_revision() {
            log::debug!(
                "忽略晚到的增量配置事件 [local_revision={}，current={}]",
                local_revision,
                prev.applied_local_revision()
            );
            return None;
        }
        let pending = *self.control.pending_dirty_mask.lock();
        let effective_mask = mask | pending;
        if effective_mask.is_empty() {
            let _guard = self.control.state_mutex.lock().await;
            self.advance_applied_local_revision(local_revision, self.applied_local_revision());
            return None;
        }
        if should_prefetch_mcp(&config, effective_mask) && !prefetch_mcp {
            *self.control.pending_dirty_mask.lock() |= effective_mask;
            log::warn!("配置事件等待应用期间新增 MCP 变更维度，已延后到下一轮重新预取 OpenAPI");
            return None;
        }

        let global_plugins_unchanged = prev.control_meta().global_plugins == config.global_plugins;
        let plan = RebuildPlan::from_mask(effective_mask, global_plugins_unchanged);
        let discovered = self.control.discovered_services.load_full();
        let ctx = IncrementalApplyCtx {
            config,
            mask,
            discovery,
            local_revision,
            effective_mask,
            discovered,
            prev,
            plan,
            is_full_reload: effective_mask.contains(ChangeMask::FULL_RELOAD),
        };
        Some((ctx, prefetched))
    }

    /// 步骤 2：在 `state_mutex` 保护下复核快照与修订号一致性并发布新代际。
    async fn commit_incremental_ctx(
        &self,
        ctx: &IncrementalApplyCtx,
        compiled: CompiledGeneration,
    ) -> IncrementalCommitOutcome {
        let lb_configs = ctx.plan.need_lb.then(|| extract_lb_configs(&ctx.config));
        let _guard = self.control.state_mutex.lock().await;
        let current_local_revision = self.applied_local_revision();
        let pending_dirty = *self.control.pending_dirty_mask.lock();
        if local_revision_is_stale(ctx.local_revision, current_local_revision, pending_dirty) {
            log::debug!(
                "忽略晚到或重复的增量配置事件 [local_revision={}，current={}]",
                ctx.local_revision,
                current_local_revision
            );
            return IncrementalCommitOutcome::Stale;
        }
        let effective_mask_now = ctx.mask | pending_dirty;
        if effective_mask_now != ctx.effective_mask
            || !Arc::ptr_eq(&self.engine.state.load_full(), &ctx.prev)
        {
            *self.control.pending_dirty_mask.lock() |= ctx.effective_mask | effective_mask_now;
            return IncrementalCommitOutcome::ConflictRetry;
        }
        let merged_count = self.commit_generation_under_lock(CommitGenerationParams {
            base: &ctx.prev,
            compiled,
            lb_configs,
            applied_revision: current_local_revision.max(ctx.local_revision),
            cleanup_plugins: ctx.plan.need_route,
            config: &ctx.config,
        });
        let needs_full_discovery_sync = ctx.is_full_reload
            || (ctx.effective_mask.contains(ChangeMask::DISCOVERY) && ctx.discovery.is_empty());
        update_pending_discovery_mask(
            &self.control.pending_dirty_mask,
            needs_full_discovery_sync,
            &ctx.discovery,
        );
        IncrementalCommitOutcome::Committed {
            merged_count,
            needs_full_discovery_sync,
        }
    }

    /// 在持 `state_mutex` 的前提下原子发布新代际快照，并同步 LB 策略、提交插件暂存集、回收未用服务与孤儿插件。
    fn commit_generation_under_lock(&self, params: CommitGenerationParams<'_>) -> usize {
        let CommitGenerationParams {
            base,
            compiled,
            lb_configs,
            applied_revision,
            cleanup_plugins,
            config,
        } = params;
        let CompiledGeneration {
            patch,
            staged_plugins,
        } = compiled;
        let new_state = base.derive(patch.with_applied_local_revision(applied_revision));
        let merged_count =
            new_state.route_registry().route_count() + new_state.dynamic_routes().len();
        if let Some((policies, health_checks)) = lb_configs {
            let lb_registry = new_state.runtime().lb_registry.clone();
            lb_registry.apply_policies(policies);
            lb_registry.apply_health_check_configs(health_checks);
        }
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
        let active_services = collect_active_lb_services(
            new_state.route_registry(),
            &self.control.discovered_services.load(),
        );
        self.engine.lb_registry().gc_unused(&active_services);
        if cleanup_plugins {
            let active_keys =
                collect_active_plugin_keys(&config.global_plugins, new_state.route_registry());
            new_state
                .runtime()
                .plugin_instance_cache
                .cleanup_orphans(&active_keys);
        }
        merged_count
    }

    /// 根据发现源同步结果更新待重试脏掩码中的 `DISCOVERY` 位。
    fn finalize_discovery_dirty_mask(&self, discovery_ok: bool) {
        let mut dirty = self.control.pending_dirty_mask.lock();
        if discovery_ok {
            dirty.remove(ChangeMask::DISCOVERY);
        } else {
            *dirty |= ChangeMask::DISCOVERY;
        }
    }

    /// 步骤 3：完成锁外发现同步、就绪标记、指标与重建日志输出。
    async fn finish_incremental_ctx(
        &self,
        ctx: IncrementalApplyCtx,
        merged_count: usize,
        needs_full_discovery_sync: bool,
    ) {
        let discovery_ok = if needs_full_discovery_sync {
            self.sync_discovery_sources().await
        } else if !ctx.discovery.is_empty() {
            self.apply_discovery_source_events(&ctx.discovery).await
        } else {
            true
        };
        self.finalize_discovery_dirty_mask(discovery_ok);
        self.mark_ready();
        self.engine
            .resources
            .metrics
            .routes_count
            .set(merged_count as i64);
        let dims = ctx.plan.dimensions();
        log::info!(
            "网关增量热更新:重建维度[{}],合并后路由总数 {} (base 显式 {} 条, 自动发现服务 {} 个)",
            dims.join(","),
            merged_count,
            ctx.config.routes.len(),
            ctx.discovered.len(),
        );
    }
}
