//! 服务发现源对账与动态兜底路由重建。
//!
//! 发现源的增删改同步由独立的 `discovery_write_lock` 串行化；动态兜底路由重建
//! 复用协调器统一的乐观提交原语，确保与配置热更新在同一状态锁边界下原子发布。

use std::collections::HashSet;
use std::sync::Arc;

use galax_config::DiscoveryDiff;
use galax_discovery::{
    DiscoveryClient, DiscoveryError, DiscoveryErrorKind, DiscoveryResult,
    build_discovery_client_from_config,
};
use galax_model::{DiscoveryConfig, ServiceName};
use tokio_util::sync::CancellationToken;

use super::{Gateway, LockedCommitOutcome, MAX_OPTIMISTIC_ATTEMPTS, build_dynamic_routes};
use crate::engine::{
    DynamicRoutesParams, GatewayGeneration, GenerationPatch, PolicySnapshot, RouteSnapshot,
    RouteSnapshotParts,
};

/// 单个服务发现源并发构建任务的返回三元组（源 ID、配置、构建结果）。
type DiscoveryClientBuildItem = (
    String,
    DiscoveryConfig,
    DiscoveryResult<Arc<dyn DiscoveryClient>>,
);

/// 并发构建一批服务发现客户端并监听停机取消信号，收口全量与增量同步两处重复的 JoinSet 样板。
fn spawn_discovery_client_builds(
    sources: Vec<DiscoveryConfig>,
    shutdown: CancellationToken,
) -> tokio::task::JoinSet<DiscoveryClientBuildItem> {
    let mut set = tokio::task::JoinSet::new();
    for source in sources {
        let id = source.id().to_string();
        let child_shutdown = shutdown.clone();
        set.spawn(async move {
            tokio::select! {
                result = build_discovery_client_from_config(&source) => (id, source, result),
                _ = child_shutdown.cancelled() => {
                    let cancelled_id = id.clone();
                    (
                        id,
                        source,
                        Err(DiscoveryError::OperationFailed {
                            source_id: cancelled_id,
                            operation: "构造服务发现客户端".to_string(),
                            kind: DiscoveryErrorKind::Unavailable,
                            details: "收到停机信号，客户端构建已取消".to_string(),
                        }),
                    )
                },
            }
        });
    }
    set
}

impl Gateway {
    /// 校验已构建的发现客户端是否仍与最新运行快照一致，通过后原子接入 Composite 并记录已同步配置。
    pub(in crate::engine) async fn commit_built_discovery_client(
        &self,
        id: &str,
        source: &DiscoveryConfig,
        client: Arc<dyn DiscoveryClient>,
    ) {
        let is_current = self
            .engine
            .state
            .load()
            .control_meta()
            .discovery_sources
            .iter()
            .any(|current| current.id() == id && current.is_enabled() && current == source);
        if is_current {
            log::info!("发现源已加入/更新 [id={}]", id);
            self.engine
                .discovery_client_handle()
                .add_client(client)
                .await;
            self.control.mark_discovery_source_synced(id, source);
        } else {
            log::info!("发现源 [id={}] 在构建期间已变更或停用，丢弃旧构建结果", id);
        }
    }

    /// 把当前权威快照中的发现源按源 diff 同步到 Composite。
    ///
    /// 本方法只获取 `discovery_write_lock`，不得在持有 `state_mutex` 时调用；获取写锁后
    /// 始终以 `engine.state` 最新快照的 `discovery_sources` 为权威目标，防止晚到的旧批次
    /// 误删新批次刚加入的源；同时仅对缺失或配置内容发生变化的源触发重建，避免全量重连风暴。
    pub(super) async fn sync_discovery_sources(&self) -> bool {
        let _discovery_guard = self.control.lock_discovery_sync().await;
        let composite = self.engine.discovery_client_handle();
        let target_sources = self
            .engine
            .state
            .load()
            .control_meta()
            .discovery_sources
            .clone();
        let target_ids: HashSet<&str> = target_sources
            .iter()
            .filter(|source| source.is_enabled())
            .map(DiscoveryConfig::id)
            .collect();
        let current_ids: HashSet<String> = composite.client_ids().into_iter().collect();

        for id in &current_ids {
            if !target_ids.contains(id.as_str()) {
                log::info!("发现源已停用或移除 [id={}]", id);
                composite.remove_client(id).await;
                self.control.forget_discovery_source(id);
            }
        }

        let to_add: Vec<DiscoveryConfig> = target_sources
            .iter()
            .filter(|source| {
                source.is_enabled()
                    && (!current_ids.contains(source.id())
                        || !self.control.is_discovery_source_synced(source))
            })
            .cloned()
            .collect();
        if to_add.is_empty() {
            return true;
        }

        let mut all_succeeded = true;
        let mut set = spawn_discovery_client_builds(to_add, self.shutdown_token());
        while let Some(result) = set.join_next().await {
            match result {
                Ok((id, source, Ok(client))) => {
                    self.commit_built_discovery_client(&id, &source, client)
                        .await;
                }
                Ok((id, _, Err(error))) => {
                    log::error!("构造发现客户端失败 [id={:?}]: {:?}", id, error);
                    all_succeeded = false;
                }
                Err(error) => {
                    log::error!("发现源构建任务异步 join 失败: {:?}", error);
                    all_succeeded = false;
                }
            }
        }
        all_succeeded
    }

    /// 应用发现源增删事件，返回本轮是否全部成功。
    pub(super) async fn apply_discovery_source_events(&self, discovery: &DiscoveryDiff) -> bool {
        let _discovery_guard = self.control.lock_discovery_sync().await;
        let composite = self.engine.discovery_client_handle();
        let current_meta = self.engine.state.load_full().control_meta().clone();
        let mut any_failed = false;

        for id in &discovery.deleted {
            let still_enabled = current_meta
                .discovery_sources
                .iter()
                .any(|source| source.id() == id && source.is_enabled());
            if still_enabled {
                log::info!("发现源 [id={}] 已被更新批次恢复，忽略旧删除事件", id);
                continue;
            }
            let removed = composite.remove_client(id).await;
            self.control.forget_discovery_source(id);
            log::info!("发现源已删除 [id={}, removed={}]", id, removed);
        }

        let mut to_build = Vec::with_capacity(discovery.upserted.len());
        for source in &discovery.upserted {
            if !source.is_enabled() {
                let removed = composite.remove_client(source.id()).await;
                self.control.forget_discovery_source(source.id());
                log::info!("发现源已停用 [id={}, removed={}]", source.id(), removed);
            } else {
                to_build.push(source.clone());
            }
        }

        if !to_build.is_empty() {
            let mut join_set = spawn_discovery_client_builds(to_build, self.shutdown_token());
            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((id, source, Ok(client))) => {
                        self.commit_built_discovery_client(&id, &source, client)
                            .await;
                    }
                    Ok((id, _, Err(error))) => {
                        any_failed = true;
                        log::error!("构造发现客户端失败 [id={:?}]: {:?}", id, error);
                    }
                    Err(error) => {
                        any_failed = true;
                        log::error!("发现客户端构建任务异常退出: {:?}", error);
                    }
                }
            }
        }

        !any_failed
    }

    /// 全量替换服务发现衍生的服务名集合。
    pub(crate) async fn replace_discovered_services(&self, services: HashSet<String>) -> bool {
        let valid_services = Arc::new(validate_discovered_services(services));
        for _ in 0..MAX_OPTIMISTIC_ATTEMPTS {
            let prev = self.engine.state.load_full();
            let compile_base = prev.clone();
            let (routes, policies) =
                match compile_discovered_route_snapshots(prev, Arc::clone(&valid_services)).await {
                    Ok(snapshots) => snapshots,
                    Err(error) => {
                        let message = format!("{error:#}");
                        self.handle_rebuild_failure("服务发现路由", &message);
                        return false;
                    }
                };
            match self
                .commit_discovered_route_snapshots(
                    &compile_base,
                    routes,
                    policies,
                    Arc::clone(&valid_services),
                )
                .await
            {
                LockedCommitOutcome::Committed((merged_count, base_routes_count)) => {
                    self.handle_rebuild_success(
                        merged_count,
                        base_routes_count,
                        valid_services.len(),
                    );
                    return true;
                }
                LockedCommitOutcome::Conflict => continue,
                LockedCommitOutcome::Stale => return false,
            }
        }

        let error = anyhow::anyhow!(
            "服务发现动态路由编译连续 {} 次遇到并发状态变化",
            MAX_OPTIMISTIC_ATTEMPTS
        );
        let message = format!("{error:#}");
        self.handle_rebuild_failure("服务发现路由", &message);
        false
    }

    /// 在协调器状态锁下核对基础快照并原子提交发现路由新代际。
    async fn commit_discovered_route_snapshots(
        &self,
        compile_base: &Arc<GatewayGeneration>,
        routes: RouteSnapshot,
        policies: PolicySnapshot,
        valid_services: Arc<HashSet<ServiceName>>,
    ) -> LockedCommitOutcome<(usize, usize)> {
        self.control
            .commit_if_base_current(&self.engine.state, compile_base, |current| {
                let new_state = Arc::new(
                    current.derive(
                        GenerationPatch::new()
                            .with_routes(routes)
                            .with_policies(policies),
                    ),
                );
                let merged_count =
                    new_state.route_registry().route_count() + new_state.dynamic_routes().len();
                let base_routes_count = new_state.route_registry().route_count();
                self.control
                    .store_discovered_services(Arc::clone(&valid_services));
                self.engine.state.store(new_state.clone());
                self.refresh_route_metrics_liveness(&new_state);
                let route_lb_services = new_state.route_lb_services();
                self.engine.lb_registry().gc_unused_where(|service| {
                    route_lb_services.contains(service) || valid_services.contains(service)
                });
                LockedCommitOutcome::Committed((merged_count, base_routes_count))
            })
            .await
    }
}

/// 锁外编译发现路由子快照（动态兜底路由与配套服务/超时策略）。
async fn compile_discovered_route_snapshots(
    prev: Arc<GatewayGeneration>,
    valid_services: Arc<HashSet<ServiceName>>,
) -> anyhow::Result<(RouteSnapshot, PolicySnapshot)> {
    tokio::task::spawn_blocking(move || -> anyhow::Result<(RouteSnapshot, PolicySnapshot)> {
        let control_meta = prev.control_meta();
        let mut policy_slots = (**prev.policy_slots()).clone();
        let routes = build_dynamic_routes(DynamicRoutesParams {
            route_registry: prev.route_registry().as_ref(),
            services: &control_meta.services,
            discovered: valid_services.as_ref(),
            global_plugin_chain: prev.global_plugin_chain(),
            prev_dynamic_routes: Some(prev.dynamic_routes().as_ref()),
            policy_slots: Some(&mut policy_slots),
        });
        let service_policies = policy_slots.extend_service_policies(
            &control_meta.services,
            valid_services.as_ref(),
            &prev.runtime().lb_registry,
            prev.global_timeouts(),
            prev.service_policies(),
        )?;
        // 发现变更仅追加服务槽位，不改写显式路由超时规格及既有服务超时，
        // 直接复用上一代预合并路由超时策略切片，避免 O(路由超时数) 重建。
        let route_timeout_policies = prev.route_timeout_policies().clone();
        let route_snapshot = RouteSnapshot::new(RouteSnapshotParts {
            registry: prev.route_registry().clone(),
            dynamic_routes: Arc::new(routes),
            global_plugin_chain: prev.global_plugin_chain().clone(),
            static_sites: Arc::clone(prev.static_sites()),
            route_lb_services: Arc::clone(prev.route_lb_services()),
        });
        let policy_snapshot = PolicySnapshot::new(
            Arc::new(policy_slots),
            service_policies,
            route_timeout_policies,
            prev.default_peer_policies().clone(),
            prev.global_timeouts().clone(),
        );
        Ok((route_snapshot, policy_snapshot))
    })
    .await
    .map_err(|error| anyhow::anyhow!("服务发现动态路由重建任务 join 失败: {error}"))?
}

/// 将外部发现结果收敛为已校验服务名，非法值只告警并跳过，不进入路由构建。
fn validate_discovered_services(services: HashSet<String>) -> HashSet<ServiceName> {
    let mut valid = HashSet::with_capacity(services.len());
    for service in services {
        match ServiceName::try_new(&service) {
            Ok(service_name) => {
                valid.insert(service_name);
            }
            Err(error) => {
                log::warn!(
                    "服务发现返回非法服务名 [{}]，已跳过动态路由生成: {}",
                    service,
                    error
                );
            }
        }
    }
    valid
}
