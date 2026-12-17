//! 配置应用编排：统一全量快照与增量事件的“准备 -> 锁外编译 -> 乐观提交 -> 锁外收尾”。
//!
//! # 设计原理（Why）
//! 全量权威快照应用与增量事件应用原本各自维护一套修订号判旧、OpenAPI 预取、
//! 锁外编译与冲突重试循环，两套实现的边界条件（脏维度累积、修订号推进与失败口径）
//! 需要手工保持同步。本模块将二者收敛到统一的 [`Gateway::apply_config`]：
//! - 入口仅负责把外部请求包装为 [`ApplyRequest`] 并把结果映射为调用方契约；
//! - 尝试循环共享统一的 [`MAX_OPTIMISTIC_ATTEMPTS`] 预算与提交原语
//!   [`ControlPlaneCoordinator::commit_if_base_current`](super::ControlPlaneCoordinator::commit_if_base_current)；
//! - 全量与增量的差异仅体现在准备阶段的有效维度/预取策略与收尾的日志口径，
//!   通过 [`ApplyMode`] 显式分支，不再各写一套并发协议。

mod commit;
mod prepare;

use std::sync::Arc;

use anyhow::Result;
use galax_config::{ChangeMask, DiscoveryDiff};
use galax_model::RuntimeConfig;

use galax_common::ConfigApplyFailureCategory;

use super::super::apply_status::discovery_sync_failure;
use super::super::{BuildError, CompiledGeneration, Gateway, PrefetchedOpenapi};
use super::{LockedCommitOutcome, MAX_OPTIMISTIC_ATTEMPTS};
use commit::ApplyCommitResult;
use prepare::{ApplyMode, ApplyRequest, PreparedApply};

/// 单次配置应用的最终结果。
enum ApplyOutcome {
    /// 已提交新代际并完成收尾。
    Applied,
    /// 事件被判定为晚到/重复/空维度或无需提交，未产生新代际。
    Ignored,
    /// 编译或提交失败，错误已记录日志并登记待重试脏维度。
    Failed(BuildError),
}

impl Gateway {
    /// 应用全量动态配置快照，失败时保留旧代际并返回错误供启动期或全量重载调用方处理。
    ///
    /// # Errors
    /// 快照编译失败或连续并发冲突重试耗尽时返回错误，同时保留旧运行态并登记
    /// 待重试脏维度交由控制面兜底对账收敛。
    pub(crate) async fn apply_dynamic(
        &self,
        config: Arc<RuntimeConfig>,
        local_revision: u64,
    ) -> Result<()> {
        match self
            .apply_config(ApplyRequest::full(config, local_revision))
            .await
        {
            ApplyOutcome::Failed(error) => Err(anyhow::Error::new(error)),
            ApplyOutcome::Applied | ApplyOutcome::Ignored => Ok(()),
        }
    }

    /// 按 [`ChangeMask`] 细粒度增量应用配置变更（零深拷贝消费 `Arc<RuntimeConfig>`）。
    ///
    /// 若锁外乐观编译期间运行态快照或待重试维度被并发更新，则在本地重试；
    /// 失败时登记待重试脏维度并交由控制面兜底对账收敛，不向监控循环向上抛错。
    pub(crate) async fn apply_config_events(
        &self,
        config: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: &DiscoveryDiff,
        local_revision: u64,
    ) {
        let request = ApplyRequest::incremental(config, mask, discovery.clone(), local_revision);
        // 增量路径失败已在 apply_config 内部统一记录日志并登记待重试脏维度，
        // 此处仅消费结果，避免重复上报同一错误。
        let _outcome = self.apply_config(request).await;
    }

    /// 统一的配置应用乐观编排主流程。
    async fn apply_config(&self, request: ApplyRequest) -> ApplyOutcome {
        let mut full_prefetched: Option<Arc<PrefetchedOpenapi>> = None;
        for attempt in 0..MAX_OPTIMISTIC_ATTEMPTS {
            let Some(prepared) = self
                .prepare_apply_attempt(&request, &mut full_prefetched)
                .await
            else {
                return ApplyOutcome::Ignored;
            };
            self.control.begin_apply_attempt(prepared.local_revision);
            let compiled: CompiledGeneration = match self.compile_selective_state(&prepared).await {
                Ok(compiled) => compiled,
                Err(error) => {
                    self.record_apply_failure(&prepared, &error);
                    return ApplyOutcome::Failed(error);
                }
            };
            match self.try_commit_apply(&prepared, compiled).await {
                LockedCommitOutcome::Committed(result) => {
                    self.finish_apply(&prepared, result).await;
                    return ApplyOutcome::Applied;
                }
                LockedCommitOutcome::Stale => {
                    self.control.abort_apply_attempt();
                    return ApplyOutcome::Ignored;
                }
                LockedCommitOutcome::Conflict => {
                    if attempt + 1 < MAX_OPTIMISTIC_ATTEMPTS {
                        log::debug!(
                            "配置应用提交发生并发快照冲突，立即执行第 {}/{} 次局部重试",
                            attempt + 1,
                            MAX_OPTIMISTIC_ATTEMPTS
                        );
                    }
                }
            }
        }
        self.exhausted_apply_outcome(request.mode, request.local_revision)
    }

    /// 生成并发冲突重试耗尽后的结果：全量模式返回错误并登记脏维度，增量模式告警后收敛。
    fn exhausted_apply_outcome(&self, mode: ApplyMode, attempted_revision: u64) -> ApplyOutcome {
        match mode {
            ApplyMode::Full => {
                self.control.mark_pending_dirty(ChangeMask::FULL_RELOAD);
                let error = BuildError::from_message(
                    ConfigApplyFailureCategory::ConcurrencyExhausted,
                    format!(
                        "全量配置编译连续 {} 次遇到并发状态变化",
                        MAX_OPTIMISTIC_ATTEMPTS
                    ),
                );
                self.control
                    .record_apply_failure(error.to_config_failure(attempted_revision));
                self.handle_rebuild_failure("动态配置", &error);
                ApplyOutcome::Failed(error)
            }
            ApplyMode::Incremental => {
                self.control.abort_apply_attempt();
                log::warn!(
                    "增量配置连续 {} 次并发冲突仍未提交，已保留 pending_dirty_mask 交由兜底对账收敛",
                    MAX_OPTIMISTIC_ATTEMPTS
                );
                ApplyOutcome::Ignored
            }
        }
    }

    /// 记录一次应用编译失败：按模式登记待重试脏维度并输出统一失败日志/指标。
    fn record_apply_failure(&self, prepared: &PreparedApply, error: &BuildError) {
        let (dirty_mask, context) = match prepared.mode {
            ApplyMode::Full => (ChangeMask::FULL_RELOAD, "动态配置"),
            ApplyMode::Incremental => (prepared.effective_mask, "动态配置(增量)"),
        };
        self.control.mark_pending_dirty(dirty_mask);
        self.control
            .record_apply_failure(error.to_config_failure(prepared.local_revision));
        self.handle_rebuild_failure(context, error);
    }

    /// 提交成功后的锁外收尾：发现源对账、脏维度收敛、就绪标记、指标与成功日志。
    async fn finish_apply(&self, prepared: &PreparedApply, committed: ApplyCommitResult) {
        let discovery_ok =
            if prepared.mode == ApplyMode::Full || committed.needs_full_discovery_sync {
                self.sync_discovery_sources().await
            } else if !prepared.discovery.is_empty() {
                self.apply_discovery_source_events(&prepared.discovery)
                    .await
            } else {
                true
            };
        self.control.finalize_discovery_dirty(discovery_ok);
        let discovery_failure =
            (!discovery_ok).then(|| discovery_sync_failure(prepared.local_revision));
        self.control
            .finalize_apply_attempt(discovery_failure, self.control.has_pending_dirty());
        self.mark_ready();
        self.engine
            .resources
            .metrics
            .routes_count
            .set(committed.merged_count as i64);

        let base_routes_count = prepared.config.routes.len();
        let discovered_count = prepared.discovered.len();
        match prepared.mode {
            ApplyMode::Full => {
                log::info!(
                    "配置热更新成功:路由总数 {}，base 显式 {} 条, 自动发现服务共 {} 个, 实际生成兜底路由 {} 条",
                    committed.merged_count,
                    base_routes_count,
                    discovered_count,
                    committed.merged_count.saturating_sub(base_routes_count)
                );
            }
            ApplyMode::Incremental => {
                let dims = prepared.plan.dimensions();
                log::info!(
                    "网关增量热更新:重建维度[{}],合并后路由总数 {} (base 显式 {} 条, 自动发现服务 {} 个)",
                    dims.join(","),
                    committed.merged_count,
                    base_routes_count,
                    discovered_count,
                );
            }
        }
    }
}
