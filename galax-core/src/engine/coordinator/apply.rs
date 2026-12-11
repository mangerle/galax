//! 配置应用与运行快照提交。
//!
//! 配置编译在控制面状态锁外执行，最终提交阶段再核对基础快照指针、实例内本地修订号和待重试
//! 维度；发现客户端构建等外部 I/O 在运行快照提交后执行，避免阻塞数据面状态切换。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;

use galax_config::{ChangeMask, DiscoveryDiff};
use galax_model::{HealthCheckConfig, LbPolicy, RuntimeConfig, ServiceName};

use super::super::{
    FullBuildParams, Gateway, GatewayGeneration, PrefetchedOpenapi, SelectiveRebuildParams,
    collect_active_plugin_keys, try_build_state, try_rebuild_state_selective,
};
use super::collect_active_lb_services;

type LbConfigMaps = (
    HashMap<String, LbPolicy>,
    HashMap<String, Option<HealthCheckConfig>>,
);

/// 全量配置编译最大重试次数。
///
/// 编译在状态锁外执行；若编译期间运行快照发生变化，则丢弃旧结果并基于新快照重编译。
const MAX_FULL_COMPILE_ATTEMPTS: usize = 3;

/// 增量路由快照编译请求。
///
/// 编译阶段只读取不可变输入，不持有控制面状态锁；调用方必须在提交前再次核对基础快照
/// 指针、配置序号和待重试维度，确保并发控制面更新不会被旧编译结果覆盖。
struct IncrementalCompileRequest {
    config: Arc<RuntimeConfig>,
    discovered: Arc<HashSet<ServiceName>>,
    prev: Arc<GatewayGeneration>,
    need_route: bool,
    need_tls: bool,
    need_mcp: bool,
    global_plugins_unchanged: bool,
}

/// 完成所有预检后的增量配置事件。
struct IncrementalEvent {
    config: Arc<RuntimeConfig>,
    mask: ChangeMask,
    discovery: DiscoveryDiff,
    local_revision: u64,
    effective_mask: ChangeMask,
    discovered: Arc<HashSet<ServiceName>>,
    prefetched: PrefetchedOpenapi,
    base_routes_count: usize,
    need_route: bool,
    need_tls: bool,
    need_mcp: bool,
    need_lb: bool,
    is_full_reload: bool,
    lb_configs: Option<LbConfigMaps>,
    prev: Arc<GatewayGeneration>,
    global_plugins_unchanged: bool,
}

/// 已提交到数据面的增量配置事件。
struct CommittedIncrementalEvent {
    config: Arc<RuntimeConfig>,
    discovery: DiscoveryDiff,
    discovered: Arc<HashSet<ServiceName>>,
    base_routes_count: usize,
    need_route: bool,
    need_tls: bool,
    need_mcp: bool,
    need_lb: bool,
    needs_full_discovery_sync: bool,
    merged_count: usize,
}

/// 增量事件构造参数对象。
struct IncrementalEventParams {
    config: Arc<RuntimeConfig>,
    mask: ChangeMask,
    discovery: DiscoveryDiff,
    local_revision: u64,
    effective_mask: ChangeMask,
    discovered: Arc<HashSet<ServiceName>>,
    prev: Arc<GatewayGeneration>,
    prefetched: PrefetchedOpenapi,
}

/// 从动态配置中提取服务级负载均衡策略与健康检查配置映射。
fn extract_lb_configs(config: &RuntimeConfig) -> LbConfigMaps {
    let mut policies = HashMap::with_capacity(config.services.len());
    let mut health_checks = HashMap::with_capacity(config.services.len());
    for (k, v) in &config.services {
        policies.insert(k.clone(), v.lb_policy);
        health_checks.insert(k.clone(), v.health_check.clone());
    }
    (policies, health_checks)
}

/// 判断事件是否因晚到或重复而应直接丢弃。
fn local_revision_is_stale(local_revision: u64, current: u64, pending_dirty: ChangeMask) -> bool {
    local_revision != 0
        && (local_revision < current || (local_revision == current && pending_dirty.is_empty()))
}

/// 按当前有效变更维度决定是否预取远程 OpenAPI。
async fn prefetch_for_effective_mask(
    config: &Arc<RuntimeConfig>,
    effective_mask: ChangeMask,
) -> (bool, PrefetchedOpenapi) {
    let prefetch_mcp = effective_mask.contains(ChangeMask::FULL_RELOAD)
        || effective_mask.intersects(ChangeMask::MCP | ChangeMask::SERVICES);
    let prefetched = if prefetch_mcp {
        galax_mcp::openapi::prefetch_openapi(config).await
    } else {
        PrefetchedOpenapi::new()
    };
    (prefetch_mcp, prefetched)
}

/// 根据最终有效变更维度构造增量编译事件。
fn build_incremental_event(params: IncrementalEventParams) -> IncrementalEvent {
    let IncrementalEventParams {
        config,
        mask,
        discovery,
        local_revision,
        effective_mask,
        discovered,
        prev,
        prefetched,
    } = params;
    let is_full_reload = effective_mask.contains(ChangeMask::FULL_RELOAD);
    let need_mcp =
        is_full_reload || effective_mask.intersects(ChangeMask::MCP | ChangeMask::SERVICES);
    let need_route = is_full_reload
        || effective_mask.intersects(
            ChangeMask::ROUTES
                | ChangeMask::GLOBAL_PLUGINS
                | ChangeMask::SERVICES
                | ChangeMask::MCP,
        );
    let need_tls = is_full_reload || effective_mask.contains(ChangeMask::TLS);
    let need_lb = is_full_reload || effective_mask.contains(ChangeMask::SERVICES);
    let global_plugins_unchanged = prev.base_config.global_plugins == config.global_plugins;
    IncrementalEvent {
        base_routes_count: config.routes.len(),
        discovered,
        lb_configs: need_lb.then(|| extract_lb_configs(&config)),
        config,
        mask,
        discovery,
        local_revision,
        effective_mask,
        prefetched,
        need_route,
        need_tls,
        need_mcp,
        need_lb,
        is_full_reload,
        prev,
        global_plugins_unchanged,
    }
}

/// 记录提交后仍需进行的发现同步维度。
fn update_pending_discovery_mask(
    pending: &parking_lot::Mutex<ChangeMask>,
    needs_full_discovery_sync: bool,
    discovery: &DiscoveryDiff,
) {
    let mut dirty = pending.lock();
    if needs_full_discovery_sync || !discovery.is_empty() {
        *dirty = ChangeMask::DISCOVERY;
    } else {
        *dirty = ChangeMask::EMPTY;
    }
}

/// 生成日志中的重建维度列表。
fn rebuild_dimensions(event: &CommittedIncrementalEvent) -> Vec<&'static str> {
    let mut dimensions = Vec::with_capacity(4);
    if event.need_route {
        dimensions.push("路由树+插件缓存");
    }
    if event.need_tls {
        dimensions.push("TLS证书管理器");
    }
    if event.need_mcp {
        dimensions.push("MCP注册表");
    }
    if event.need_lb {
        dimensions.push("LB策略+健康检查");
    }
    dimensions
}

impl Gateway {
    /// 在阻塞线程池中编译全量运行快照。
    async fn compile_full_state(
        &self,
        config: Arc<RuntimeConfig>,
        discovered: Arc<HashSet<ServiceName>>,
        prev: Arc<GatewayGeneration>,
        prefetched: Arc<PrefetchedOpenapi>,
    ) -> anyhow::Result<(GatewayGeneration, usize)> {
        let default_paths = self.control.default_cert_paths.clone();
        let instance_cache = prev.runtime.plugin_instance_cache.clone();
        let lb_registry = prev.runtime.lb_registry.clone();
        tokio::task::spawn_blocking(move || {
            let default_paths = default_paths
                .as_ref()
                .map(|(cert, key)| (cert.as_str(), key.as_str()));
            try_build_state(FullBuildParams {
                base_config: config,
                discovered: &discovered,
                default_cert_paths: default_paths,
                prefetched: &prefetched,
                instance_cache: &instance_cache,
                global_timeouts: &prev.global_timeouts,
                lb_registry: &lb_registry,
                runtime: prev.runtime.clone(),
            })
        })
        .await
        .map_err(|error| anyhow::anyhow!("重建 state 任务 join 失败: {error}"))?
    }

    /// 在阻塞线程池中编译增量运行快照。
    async fn compile_incremental_state(
        &self,
        request: IncrementalCompileRequest,
        prefetched: Arc<PrefetchedOpenapi>,
    ) -> anyhow::Result<GatewayGeneration> {
        let IncrementalCompileRequest {
            config,
            discovered,
            prev,
            need_route,
            need_tls,
            need_mcp,
            global_plugins_unchanged,
        } = request;
        let default_paths = self.control.default_cert_paths.clone();
        let instance_cache = prev.runtime.plugin_instance_cache.clone();
        let lb_registry = prev.runtime.lb_registry.clone();
        tokio::task::spawn_blocking(move || {
            let default_paths = default_paths
                .as_ref()
                .map(|(cert, key)| (cert.as_str(), key.as_str()));
            try_rebuild_state_selective(SelectiveRebuildParams {
                base_config: config,
                discovered: &discovered,
                default_cert_paths: default_paths,
                prev: &prev,
                need_route,
                need_tls,
                need_mcp,
                global_plugins_unchanged,
                prefetched: &prefetched,
                instance_cache: &instance_cache,
                global_timeouts: &prev.global_timeouts,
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
    pub fn update_mcp_service_tools(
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
            let Some(mcp) = current.mcp.update_tools(service_id, pairs.clone()) else {
                return current.clone();
            };
            updated = true;
            let mut next_state = (**current).clone();
            next_state.generation_id = next_state.generation_id.saturating_add(1);
            next_state.mcp = mcp;
            Arc::new(next_state)
        });
        updated
    }

    /// 应用动态配置 (全量重构)。
    ///
    /// `local_revision` 为配置仓库本地修订号；0 表示调用方没有可用序号。非零序号用于阻止晚到的
    /// 旧配置覆盖已应用的新配置。全量编译在状态锁外执行；若编译期间运行快照变化，会在
    /// 有界重试次数内基于新快照重编译。
    ///
    /// 返回 `Ok(())` 表示 state 已切换;`Err` 表示构建失败、旧 state 保留。
    ///
    /// # Errors
    /// 路由、插件、TLS、MCP 或服务发现配置构建失败时返回错误，并保持旧运行快照不变。
    pub async fn apply_dynamic(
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
        let (new_policies, hc_configs) = extract_lb_configs(&config);
        for _ in 0..MAX_FULL_COMPILE_ATTEMPTS {
            let prev = self.engine.state.load_full();
            if local_revision != 0 && local_revision < prev.applied_local_revision {
                return Ok(());
            }
            let discovered = self.control.discovered_services.load_full();
            let compile_base = prev.clone();
            let (mut new_state, merged_count) = match self
                .compile_full_state(config.clone(), discovered.clone(), prev, prefetched.clone())
                .await
            {
                Ok(result) => result,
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
            let current_state = self.engine.state.load_full();
            if !Arc::ptr_eq(&current_state, &compile_base) {
                drop(_guard);
                continue;
            }

            let lb_registry = new_state.runtime.lb_registry.clone();
            lb_registry.apply_policies(new_policies.clone()).await;
            lb_registry
                .apply_health_check_configs(hc_configs.clone())
                .await;
            let active_services =
                collect_active_lb_services(&new_state.route_registry, &discovered);
            new_state.applied_local_revision = current_local_revision.max(local_revision);
            let plugin_instance_cache = new_state.runtime.plugin_instance_cache.clone();
            let new_state = Arc::new(new_state);
            self.engine
                .resources
                .metrics
                .set_applied_local_revision(new_state.applied_local_revision);
            let active_keys =
                collect_active_plugin_keys(&config.global_plugins, &new_state.route_registry);
            self.engine.state.store(new_state);
            self.engine.lb_registry().gc_unused(&active_services);
            plugin_instance_cache.cleanup_orphans(&active_keys);

            // 运行快照先提交；发现客户端构建可能包含网络 I/O，必须在释放状态锁后执行。
            *self.control.pending_dirty_mask.lock() = ChangeMask::DISCOVERY;
            drop(_guard);

            let discovery_ok = self.sync_discovery_sources(&config).await;
            *self.control.pending_dirty_mask.lock() = if discovery_ok {
                ChangeMask::EMPTY
            } else {
                ChangeMask::DISCOVERY
            };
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
    /// `local_revision` 为配置仓库本地修订号；0 表示调用方没有可用序号。相同序号且无脏维度时
    /// 视为重复事件跳过；相同序号存在脏维度时允许重试；更小序号直接丢弃。编译在状态锁外
    /// 执行，提交前若发现运行快照或待重试维度变化，会保留脏维度并等待下一轮重试。
    pub async fn apply_config_events(
        &self,
        config_arc: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: &DiscoveryDiff,
        local_revision: u64,
    ) {
        let Some(event) = self
            .prepare_incremental_event(config_arc, mask, discovery.clone(), local_revision)
            .await
        else {
            return;
        };
        let Some(committed) = self.compile_and_commit_event(event).await else {
            return;
        };
        self.finish_incremental_event(committed).await;
    }

    /// 完成序号、预取、变更维度和编译基底校验。
    async fn prepare_incremental_event(
        &self,
        config: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: DiscoveryDiff,
        local_revision: u64,
    ) -> Option<IncrementalEvent> {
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
        let effective_before = (mask | pending).without(ChangeMask::USERS);
        let (prefetch_mcp, prefetched) =
            prefetch_for_effective_mask(&config, effective_before).await;

        let prev = self.engine.state.load_full();
        if local_revision != 0 && local_revision < prev.applied_local_revision {
            log::debug!(
                "忽略晚到的增量配置事件 [local_revision={}，current={}]",
                local_revision,
                prev.applied_local_revision
            );
            return None;
        }
        let pending = *self.control.pending_dirty_mask.lock();
        let effective_mask = (mask | pending).without(ChangeMask::USERS);
        if effective_mask.is_empty() {
            let _guard = self.control.state_mutex.lock().await;
            self.advance_applied_local_revision(local_revision, self.applied_local_revision());
            return None;
        }
        let is_full_reload = effective_mask.contains(ChangeMask::FULL_RELOAD);
        let need_mcp =
            is_full_reload || effective_mask.intersects(ChangeMask::MCP | ChangeMask::SERVICES);
        if need_mcp && !prefetch_mcp {
            *self.control.pending_dirty_mask.lock() |= effective_mask;
            log::warn!("配置事件等待应用期间新增 MCP 变更维度，已延后到下一轮重新预取 OpenAPI");
            return None;
        }
        let discovered = self.control.discovered_services.load_full();
        Some(build_incremental_event(IncrementalEventParams {
            config,
            mask,
            discovery,
            local_revision,
            effective_mask,
            discovered,
            prev,
            prefetched,
        }))
    }

    /// 在锁外完成增量快照编译，再执行带版本保护的提交。
    async fn compile_and_commit_event(
        &self,
        event: IncrementalEvent,
    ) -> Option<CommittedIncrementalEvent> {
        let request = IncrementalCompileRequest {
            config: event.config.clone(),
            discovered: event.discovered.clone(),
            prev: event.prev.clone(),
            need_route: event.need_route,
            need_tls: event.need_tls,
            need_mcp: event.need_mcp,
            global_plugins_unchanged: event.global_plugins_unchanged,
        };
        let new_state = match self
            .compile_incremental_state(request, Arc::new(event.prefetched.clone()))
            .await
        {
            Ok(state) => state,
            Err(error) => {
                *self.control.pending_dirty_mask.lock() |= event.effective_mask;
                self.handle_rebuild_failure("动态配置(增量)", &error);
                return None;
            }
        };
        self.commit_incremental_event(event, new_state).await
    }

    /// 在控制面唯一写锁内核对版本、应用 LB 配置并发布新快照。
    async fn commit_incremental_event(
        &self,
        mut event: IncrementalEvent,
        mut new_state: GatewayGeneration,
    ) -> Option<CommittedIncrementalEvent> {
        let _guard = self.control.state_mutex.lock().await;
        let current_local_revision = self.applied_local_revision();
        let pending_dirty = *self.control.pending_dirty_mask.lock();
        if local_revision_is_stale(event.local_revision, current_local_revision, pending_dirty) {
            log::debug!(
                "忽略晚到或重复的增量配置事件 [local_revision={}，current={}]",
                event.local_revision,
                current_local_revision
            );
            return None;
        }
        let effective_mask_now = (event.mask | pending_dirty).without(ChangeMask::USERS);
        if effective_mask_now != event.effective_mask
            || !Arc::ptr_eq(&self.engine.state.load_full(), &event.prev)
        {
            *self.control.pending_dirty_mask.lock() |= event.effective_mask | effective_mask_now;
            log::debug!("配置编译期间运行快照或待重试维度已变化，丢弃旧编译结果并等待下一次重试");
            return None;
        }
        let merged_count = new_state.route_registry.route_count() + new_state.dynamic_routes.len();
        if let Some((policies, health_checks)) = event.lb_configs.take() {
            let lb_registry = new_state.runtime.lb_registry.clone();
            lb_registry.apply_policies(policies).await;
            lb_registry.apply_health_check_configs(health_checks).await;
        }
        let needs_full_discovery_sync = event.is_full_reload
            || (event.effective_mask.contains(ChangeMask::DISCOVERY) && event.discovery.is_empty());
        new_state.applied_local_revision = current_local_revision.max(event.local_revision);
        let new_state = Arc::new(new_state);
        self.engine
            .resources
            .metrics
            .set_applied_local_revision(new_state.applied_local_revision);
        self.engine.state.store(new_state.clone());
        let active_services = collect_active_lb_services(
            &new_state.route_registry,
            &self.control.discovered_services.load(),
        );
        self.engine.lb_registry().gc_unused(&active_services);
        update_pending_discovery_mask(
            &self.control.pending_dirty_mask,
            needs_full_discovery_sync,
            &event.discovery,
        );
        if event.need_route {
            let active_keys =
                collect_active_plugin_keys(&event.config.global_plugins, &new_state.route_registry);
            new_state
                .runtime
                .plugin_instance_cache
                .cleanup_orphans(&active_keys);
        }
        Some(CommittedIncrementalEvent {
            config: event.config,
            discovery: event.discovery,
            discovered: event.discovered,
            base_routes_count: event.base_routes_count,
            need_route: event.need_route,
            need_tls: event.need_tls,
            need_mcp: event.need_mcp,
            need_lb: event.need_lb,
            needs_full_discovery_sync,
            merged_count,
        })
    }

    /// 完成提交后的发现同步、就绪标记和成功日志。
    async fn finish_incremental_event(&self, committed: CommittedIncrementalEvent) {
        let discovery_ok = if committed.needs_full_discovery_sync {
            self.sync_discovery_sources(&committed.config).await
        } else if !committed.discovery.is_empty() {
            self.apply_discovery_source_events(&committed.discovery)
                .await
        } else {
            true
        };
        {
            let mut dirty = self.control.pending_dirty_mask.lock();
            if discovery_ok {
                dirty.remove(ChangeMask::DISCOVERY);
            } else {
                *dirty |= ChangeMask::DISCOVERY;
            }
        }
        self.mark_ready();
        self.engine
            .resources
            .metrics
            .routes_count
            .set(committed.merged_count as i64);
        let dims = rebuild_dimensions(&committed);
        log::info!(
            "网关增量热更新:重建维度[{}],合并后路由总数 {} (base 显式 {} 条, 自动发现服务 {} 个)",
            dims.join(","),
            committed.merged_count,
            committed.base_routes_count,
            committed.discovered.len(),
        );
    }
}
