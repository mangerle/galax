use std::collections::HashSet;
use std::sync::Arc;

use galax_config::DiscoveryDiff;
use galax_discovery::{
    DiscoveryClient, DiscoveryError, DiscoveryErrorKind, DiscoveryResult,
    build_discovery_client_from_config,
};
use galax_model::{DiscoveryConfig, ServiceName};
use tokio_util::sync::CancellationToken;

use super::{Gateway, build_dynamic_routes, collect_active_lb_services};
use crate::engine::{DynamicRoutesParams, GenerationPatch, PolicySnapshot, RouteSnapshot};

/// 动态路由锁外编译最大重试次数。
const MAX_DYNAMIC_ROUTE_COMPILE_ATTEMPTS: usize = 3;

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
            self.control
                .synced_discovery_sources
                .lock()
                .insert(id.to_string(), source.clone());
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
        let _discovery_guard = self.control.discovery_write_lock.lock().await;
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
                self.control.synced_discovery_sources.lock().remove(id);
            }
        }

        let to_add: Vec<DiscoveryConfig> = {
            let synced = self.control.synced_discovery_sources.lock();
            target_sources
                .iter()
                .filter(|source| {
                    source.is_enabled()
                        && (!current_ids.contains(source.id())
                            || synced.get(source.id()) != Some(*source))
                })
                .cloned()
                .collect()
        };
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
        let _discovery_guard = self.control.discovery_write_lock.lock().await;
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
            self.control.synced_discovery_sources.lock().remove(id);
            log::info!("发现源已删除 [id={}, removed={}]", id, removed);
        }

        let mut to_build = Vec::with_capacity(discovery.upserted.len());
        for source in &discovery.upserted {
            if !source.is_enabled() {
                let removed = composite.remove_client(source.id()).await;
                self.control
                    .synced_discovery_sources
                    .lock()
                    .remove(source.id());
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
        for _ in 0..MAX_DYNAMIC_ROUTE_COMPILE_ATTEMPTS {
            let prev = self.engine.state.load_full();
            let control_meta = prev.control_meta().clone();
            let route_registry = prev.route_registry().clone();
            let global_timeouts = prev.global_timeouts().clone();
            let global_plugin_chain = prev.global_plugin_chain().clone();
            let lb_registry = prev.runtime().lb_registry.clone();
            let prev_policy_slots = prev.policy_slots().clone();
            let services_for_build = valid_services.clone();
            let prev_dynamic_routes = prev.dynamic_routes().clone();
            let compile_base = prev.clone();
            let build_result = tokio::task::spawn_blocking(move || {
                let mut policy_slots = (*prev_policy_slots).clone();
                let routes = build_dynamic_routes(DynamicRoutesParams {
                    route_registry: &route_registry,
                    services: &control_meta.services,
                    discovered: &services_for_build,
                    global_plugin_chain: &global_plugin_chain,
                    prev_dynamic_routes: Some(prev_dynamic_routes.as_ref()),
                    policy_slots: Some(&mut policy_slots),
                });
                let policies = policy_slots.ensure_and_build_service_policies(
                    &control_meta.services,
                    &services_for_build,
                    &lb_registry,
                    &global_timeouts,
                );
                let timeout_policies =
                    policy_slots.build_route_timeout_policies(&policies, &global_timeouts);
                (routes, policies, timeout_policies, Arc::new(policy_slots))
            })
            .await;
            let (dynamic_routes, service_policies, route_timeout_policies, policy_slots) =
                match build_result {
                    Ok(quad) => quad,
                    Err(error) => {
                        let error = anyhow::anyhow!("服务发现动态路由重建任务 join 失败: {error}");
                        self.handle_rebuild_failure("服务发现路由", &error);
                        return false;
                    }
                };

            let _guard = self.control.state_mutex.lock().await;
            if !Arc::ptr_eq(&self.engine.state.load_full(), &compile_base) {
                drop(_guard);
                continue;
            }
            let discovered_count = valid_services.len();
            let routes = RouteSnapshot::new(
                compile_base.route_registry().clone(),
                Arc::new(dynamic_routes),
                compile_base.global_plugin_chain().clone(),
            );
            let policies = PolicySnapshot::new(
                policy_slots,
                service_policies,
                route_timeout_policies,
                compile_base.default_peer_policies().clone(),
                compile_base.global_timeouts().clone(),
            );
            let new_state = Arc::new(
                compile_base.derive(
                    GenerationPatch::new()
                        .with_routes(routes)
                        .with_policies(policies),
                ),
            );
            let merged_count =
                new_state.route_registry().route_count() + new_state.dynamic_routes().len();
            let base_routes_count = new_state.route_registry().route_count();

            self.control
                .discovered_services
                .store(valid_services.clone());
            self.engine.state.store(new_state.clone());
            let active_services = collect_active_lb_services(
                new_state.route_registry(),
                &self.control.discovered_services.load(),
            );
            self.engine.lb_registry().gc_unused(&active_services);
            drop(_guard);

            self.handle_rebuild_success(merged_count, base_routes_count, discovered_count);
            return true;
        }

        let error = anyhow::anyhow!("服务发现动态路由编译连续遇到并发状态变化");
        self.handle_rebuild_failure("服务发现路由", &error);
        false
    }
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
