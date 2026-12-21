//! 配置应用请求建模、锁外准备与选择性编译。
//!
//! 将全量/增量两条路径共享的请求参数、持久化预取与阻塞线程池编译收口于此，
//! 使编排层只关注尝试循环与提交收尾，而不必关心预取缓存与脏维度判旧细节。

use std::collections::HashSet;
use std::sync::Arc;

use galax_config::{ChangeMask, DiscoveryDiff};
use galax_model::{McpServiceConfig, RuntimeConfig, ServiceName};

use super::super::super::{
    BuildError, CompiledGeneration, Gateway, GatewayGeneration, PrefetchedOpenapi,
    SelectiveRebuildParams, try_rebuild_state_selective,
};
use super::super::plan::{RebuildPlan, local_revision_is_stale, should_prefetch_mcp};

/// 配置应用模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApplyMode {
    /// 全量权威快照应用：强制全维度重建，编译失败向调用方回传错误。
    Full,
    /// 增量事件应用：按有效变更掩码选择性重建，失败登记脏维度并交由兜底对账。
    Incremental,
}

/// 统一配置应用请求（收敛全量/增量入口的参数列表）。
pub(crate) struct ApplyRequest {
    pub(crate) config: Arc<RuntimeConfig>,
    pub(crate) mode: ApplyMode,
    pub(crate) mask: ChangeMask,
    pub(crate) discovery: DiscoveryDiff,
    pub(crate) local_revision: u64,
}

impl ApplyRequest {
    /// 构造全量权威快照应用请求。
    pub(crate) fn full(config: Arc<RuntimeConfig>, local_revision: u64) -> Self {
        Self {
            config,
            mode: ApplyMode::Full,
            mask: ChangeMask::FULL_RELOAD,
            discovery: DiscoveryDiff::default(),
            local_revision,
        }
    }

    /// 构造增量事件应用请求。
    pub(crate) fn incremental(
        config: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: DiscoveryDiff,
        local_revision: u64,
    ) -> Self {
        Self {
            config,
            mode: ApplyMode::Incremental,
            mask,
            discovery,
            local_revision,
        }
    }
}

/// 单次乐观尝试的锁外准备产物：编译基准、有效变更维度与预取结果。
pub(super) struct PreparedApply {
    pub(super) config: Arc<RuntimeConfig>,
    pub(super) mode: ApplyMode,
    pub(super) mask: ChangeMask,
    pub(super) discovery: DiscoveryDiff,
    pub(super) local_revision: u64,
    pub(super) effective_mask: ChangeMask,
    pub(super) discovered: Arc<HashSet<ServiceName>>,
    pub(super) prev: Arc<GatewayGeneration>,
    pub(super) plan: RebuildPlan,
    pub(super) prefetched: Arc<PrefetchedOpenapi>,
    pub(super) is_full_reload: bool,
}

/// 记录被判定为晚到的全量配置快照调试日志。
fn log_ignored_stale_snapshot(local_revision: u64, current_revision: u64) {
    log::debug!(
        "忽略晚到的全量配置快照 [local_revision={}，current={}]",
        local_revision,
        current_revision
    );
}

/// 记录被判定为晚到或重复的增量配置事件调试日志。
fn log_ignored_stale_event(local_revision: u64, current_revision: u64) {
    log::debug!(
        "忽略晚到或重复的增量配置事件 [local_revision={}，current={}]",
        local_revision,
        current_revision
    );
}

/// 计算增量 MCP 变更中需要重新拉取/解析 OpenAPI 的服务列表。
///
/// 全量重载预取全部启用服务；MCP 维度变更仅挑选相对前置快照发生配置变化的服务，
/// 未变化服务由快照构建阶段复用既有已编译工具集合。
fn services_needing_prefetch(
    config: &RuntimeConfig,
    prev: &GatewayGeneration,
    effective_mask: ChangeMask,
) -> Vec<McpServiceConfig> {
    if effective_mask.contains(ChangeMask::FULL_RELOAD) {
        return config
            .mcp_services
            .iter()
            .filter(|service| service.enabled)
            .cloned()
            .collect();
    }
    if !effective_mask.contains(ChangeMask::MCP) {
        return Vec::new();
    }
    let previous_services = &prev.control_meta().mcp_services;
    config
        .mcp_services
        .iter()
        .filter(|service| service.enabled)
        .filter(|service| {
            !previous_services
                .iter()
                .any(|old| old.id == service.id && old == *service)
        })
        .cloned()
        .collect()
}

/// 按需预取增量配置事件的远程 OpenAPI 内容（仅预取发生变化的 MCP 服务）。
async fn prefetch_incremental_openapi(services: &[McpServiceConfig]) -> Arc<PrefetchedOpenapi> {
    if services.is_empty() {
        Arc::new(PrefetchedOpenapi::new())
    } else {
        Arc::new(galax_mcp::openapi::prefetch_openapi_services(services).await)
    }
}

impl Gateway {
    /// 准备一次应用尝试；返回 `None` 表示事件已过时、无有效维度或应延后重试。
    ///
    /// `full_prefetched` 用于缓存全量模式在多次并发冲突重试间复用的 OpenAPI 预取结果，
    /// 避免同一批快照反复发起远程拉取；增量模式每次重新按有效掩码决定是否预取。
    pub(super) async fn prepare_apply_attempt(
        &self,
        request: &ApplyRequest,
        full_prefetched: &mut Option<Arc<PrefetchedOpenapi>>,
    ) -> Option<PreparedApply> {
        match request.mode {
            ApplyMode::Full => self.prepare_full_attempt(request, full_prefetched).await,
            ApplyMode::Incremental => self.prepare_incremental_attempt(request).await,
        }
    }

    /// 全量模式准备：修订号判旧、预取远程 OpenAPI 并基于最新代际生成全量重建计划。
    async fn prepare_full_attempt(
        &self,
        request: &ApplyRequest,
        full_prefetched: &mut Option<Arc<PrefetchedOpenapi>>,
    ) -> Option<PreparedApply> {
        let current_revision = self.applied_local_revision();
        if request.local_revision != 0 && request.local_revision < current_revision {
            log_ignored_stale_snapshot(request.local_revision, current_revision);
            return None;
        }
        let prefetched = match full_prefetched {
            Some(prefetched) => Arc::clone(prefetched),
            None => {
                let fetched = Arc::new(galax_mcp::openapi::prefetch_openapi(&request.config).await);
                *full_prefetched = Some(Arc::clone(&fetched));
                fetched
            }
        };
        let prev = self.load_generation_for_revision(request.local_revision)?;
        Some(PreparedApply {
            config: Arc::clone(&request.config),
            mode: ApplyMode::Full,
            mask: request.mask,
            discovery: request.discovery.clone(),
            local_revision: request.local_revision,
            effective_mask: ChangeMask::FULL_RELOAD,
            discovered: self.control.discovered_services(),
            prev,
            plan: RebuildPlan::full(),
            prefetched,
            is_full_reload: true,
        })
    }

    /// 增量模式准备：修订号与待重试脏维度判旧、按需预取 OpenAPI 并推导选择性重建计划。
    async fn prepare_incremental_attempt(&self, request: &ApplyRequest) -> Option<PreparedApply> {
        let current_revision = self.applied_local_revision();
        let pending = self.control.pending_dirty_mask();
        if local_revision_is_stale(request.local_revision, current_revision, pending) {
            log_ignored_stale_event(request.local_revision, current_revision);
            return None;
        }
        let effective_mask = request.mask | pending;
        let prefetch_mcp = should_prefetch_mcp(effective_mask);
        let prev = self.load_generation_for_revision(request.local_revision)?;
        let prefetch_services = services_needing_prefetch(&request.config, &prev, effective_mask);
        let prefetched = prefetch_incremental_openapi(&prefetch_services).await;
        if !self
            .ensure_incremental_mask_ready(request, effective_mask, prefetch_mcp)
            .await
        {
            return None;
        }
        let global_plugins_unchanged =
            prev.control_meta().global_plugins.as_ref() == &request.config.global_plugins;
        Some(PreparedApply {
            config: Arc::clone(&request.config),
            mode: ApplyMode::Incremental,
            mask: request.mask,
            discovery: request.discovery.clone(),
            local_revision: request.local_revision,
            effective_mask,
            discovered: self.control.discovered_services(),
            prev,
            plan: RebuildPlan::from_mask(effective_mask, global_plugins_unchanged),
            prefetched,
            is_full_reload: effective_mask.contains(ChangeMask::FULL_RELOAD),
        })
    }

    /// 加载最新代际并校验事件修订号未晚于当前已应用修订号。
    fn load_generation_for_revision(&self, local_revision: u64) -> Option<Arc<GatewayGeneration>> {
        let prev = self.engine.state.load_full();
        if local_revision != 0 && local_revision < prev.applied_local_revision() {
            log_ignored_stale_event(local_revision, prev.applied_local_revision());
            return None;
        }
        Some(prev)
    }

    /// 校验增量有效掩码：空掩码推进本地修订号，新增 MCP 维度缺预取时延后重试。
    async fn ensure_incremental_mask_ready(
        &self,
        request: &ApplyRequest,
        effective_mask: ChangeMask,
        prefetch_mcp: bool,
    ) -> bool {
        if effective_mask.is_empty() {
            let _guard = self.control.lock_state().await;
            self.advance_applied_local_revision(
                request.local_revision,
                self.applied_local_revision(),
            );
            return false;
        }
        if should_prefetch_mcp(effective_mask) && !prefetch_mcp {
            self.control.mark_pending_dirty(effective_mask);
            log::warn!("配置事件等待应用期间新增 MCP 变更维度，已延后到下一轮重新预取 OpenAPI");
            return false;
        }
        true
    }

    /// 在阻塞线程池中基于不可变配置与前置代际编译新运行快照补丁。
    pub(super) async fn compile_selective_state(
        &self,
        prepared: &PreparedApply,
    ) -> Result<CompiledGeneration, BuildError> {
        let config = Arc::clone(&prepared.config);
        let discovered = Arc::clone(&prepared.discovered);
        let prev = Arc::clone(&prepared.prev);
        let prefetched = Arc::clone(&prepared.prefetched);
        let plan = prepared.plan;
        let plan_mask = prepared.effective_mask;
        let default_paths = self.control.default_cert_paths();
        let instance_cache = prev.runtime().plugin_instance_cache.clone();
        let lb_registry = prev.runtime().lb_registry.clone();
        match tokio::task::spawn_blocking(move || {
            let default_paths = default_paths
                .as_ref()
                .map(|(cert, key)| (cert.as_str(), key.as_str()));
            try_rebuild_state_selective(SelectiveRebuildParams {
                base_config: config,
                change_mask: plan_mask,
                discovered: &discovered,
                default_cert_paths: default_paths,
                prev: &prev,
                need_route: plan.need_route,
                need_lb: plan.need_lb,
                need_tls: plan.need_tls,
                need_mcp: plan.need_mcp,
                need_l4: plan.need_l4,
                need_grpc_transcode: plan.need_grpc_transcode,
                global_plugins_unchanged: plan.global_plugins_unchanged,
                prefetched: &prefetched,
                instance_cache: &instance_cache,
                global_timeouts: prev.global_timeouts(),
                lb_registry: &lb_registry,
            })
        })
        .await
        {
            Ok(result) => result,
            Err(error) => Err(BuildError::generic(anyhow::anyhow!(
                "重建 state 任务 join 失败: {error}"
            ))),
        }
    }
}
