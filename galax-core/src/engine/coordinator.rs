use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;

use galax_common::{HealthCheckConfig, LbPolicy, RuntimeConfig, ServiceName};
use galax_config::{ChangeMask, DiscoveryDiff};
use galax_discovery::build_discovery_client_from_config;
use galax_router::{RouteRegistry, UpstreamTarget};

use super::{
    CompiledRoute, Gateway, PrefetchedOpenapi, SelectiveRebuildParams, build_dynamic_routes,
    collect_active_plugin_keys, try_build_state, try_rebuild_state_selective,
};

type LbConfigMaps = (
    HashMap<String, LbPolicy>,
    HashMap<String, Option<HealthCheckConfig>>,
);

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

impl Gateway {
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
            next_state.mcp = mcp;
            Arc::new(next_state)
        });
        updated
    }

    /// 应用动态配置 (全量重构)。
    ///
    /// 返回 `Ok(())` 表示 state 已切换;`Err` 表示构建失败、旧 state 保留。
    pub async fn apply_dynamic(&self, config: Arc<RuntimeConfig>) -> Result<()> {
        let prefetched = galax_mcp::openapi::prefetch_openapi(&config).await;
        let _guard = self.control.state_mutex.lock().await;
        let discovered = self.control.discovered_services.load_full();
        let base_routes_count = config.routes.len();
        let config_arc = config;
        let (new_policies, hc_configs) = extract_lb_configs(&config_arc);

        let config_for_build = config_arc.clone();
        let default_paths_owned = self.control.default_cert_paths.clone();
        let discovered_for_build = discovered.clone();
        let instance_cache = self.control.plugin_instance_cache.clone();
        let global_timeouts = self.engine.state.load().global_timeouts.clone();
        let lb_registry = self.engine.lb_registry.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_build_state(
                config_for_build,
                &discovered_for_build,
                default_paths,
                &prefetched,
                &instance_cache,
                &global_timeouts,
                &lb_registry,
            )
        })
        .await;

        let (new_state, merged_count) = match build_result {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                *self.control.pending_dirty_mask.lock() |= ChangeMask::FULL_RELOAD;
                self.handle_rebuild_failure("动态配置", &e);
                return Err(e);
            }
            Err(e) => {
                *self.control.pending_dirty_mask.lock() |= ChangeMask::FULL_RELOAD;
                let err = anyhow::anyhow!("重建 state 任务 join 失败: {e}");
                self.handle_rebuild_failure("动态配置", &err);
                return Err(err);
            }
        };

        self.engine.lb_registry.apply_policies(new_policies).await;
        self.engine
            .lb_registry
            .apply_health_check_configs(hc_configs)
            .await;
        let discovery_ok = self.sync_discovery_sources(&config_arc).await;
        let active_services = collect_active_lb_services(&new_state.route_registry, &discovered);
        self.engine.state.store(Arc::new(new_state));
        self.engine.lb_registry.gc_unused(&active_services);

        *self.control.pending_dirty_mask.lock() = if discovery_ok {
            ChangeMask::EMPTY
        } else {
            ChangeMask::DISCOVERY
        };
        drop(_guard);

        self.handle_rebuild_success(merged_count, base_routes_count, discovered.len());
        Ok(())
    }

    /// 锁外调用方使用的发现源同步入口：固定按 state -> discovery 锁顺序串行化。
    pub async fn sync_discovery_sources_safe(&self) -> bool {
        let _state_guard = self.control.state_mutex.lock().await;
        let config = self.engine.state.load_full().base_config.clone();
        self.sync_discovery_sources(&config).await
    }

    /// 把 `base_config` 的发现源全量同步到 Composite。
    ///
    /// 调用方必须持有 `state_mutex`；本方法再获取 `discovery_write_lock`，与增量
    /// 发现源批次共用同一串行域，旧批次无法删除新批次刚加入的源。
    async fn sync_discovery_sources(&self, config: &RuntimeConfig) -> bool {
        let _discovery_guard = self.control.discovery_write_lock.lock().await;
        let composite = &self.control.discovery;
        {
            let last = self.control.last_synced_discovery.lock();
            if last
                .as_ref()
                .is_some_and(|prev| *prev == config.discovery_sources)
            {
                return true;
            }
        }
        let target_ids: HashSet<String> = config
            .discovery_sources
            .iter()
            .filter(|s| s.is_enabled())
            .map(|s| s.id().to_string())
            .collect();
        let current_ids: HashSet<String> = composite.client_ids().into_iter().collect();

        for id in current_ids.iter() {
            if !target_ids.contains(id.as_str()) {
                log::info!("发现源已停用或移除 [id={}]", id);
                composite.remove_client(id).await;
            }
        }

        let to_add: Vec<_> = config
            .discovery_sources
            .iter()
            .filter(|s| s.is_enabled())
            .cloned()
            .collect();
        let mut all_succeeded = true;
        if !to_add.is_empty() {
            let mut set = tokio::task::JoinSet::new();
            for src in to_add {
                let shutdown = self.shutdown_token();
                set.spawn(async move {
                    let id = src.id().to_string();
                    tokio::select! {
                        result = build_discovery_client_from_config(&src) => {
                            (id, result)
                        }
                        _ = shutdown.cancelled() => {
                            (id, Err(anyhow::anyhow!("收到停机信号，发现客户端构建已取消")))
                        }
                    }
                });
            }
            while let Some(res) = set.join_next().await {
                match res {
                    Ok((id, Ok(client))) => {
                        let still_current = config
                            .discovery_sources
                            .iter()
                            .any(|source| source.id() == id && source.is_enabled());
                        if still_current {
                            log::info!("发现源已加入 [id={}]", id);
                            composite.add_client(client).await;
                        } else {
                            log::info!("发现源 [id={}] 已变更或停用，丢弃旧构建结果", id);
                        }
                    }
                    Ok((id, Err(e))) => {
                        log::error!("构造发现客户端失败 [id={:?}]: {:?}", id, e);
                        all_succeeded = false;
                    }
                    Err(e) => {
                        log::error!("发现源构建任务异步 join 失败: {:?}", e);
                        all_succeeded = false;
                    }
                }
            }
        }
        if all_succeeded {
            *self.control.last_synced_discovery.lock() = Some(config.discovery_sources.clone());
        } else {
            *self.control.last_synced_discovery.lock() = None;
        }
        all_succeeded
    }

    /// 按 [`ChangeMask`] 细粒度增量应用配置变更（零深拷贝消费 `Arc<RuntimeConfig>`）。
    pub async fn apply_config_events(
        &self,
        config_arc: Arc<RuntimeConfig>,
        mask: ChangeMask,
        discovery: &DiscoveryDiff,
    ) {
        let _guard = self.control.state_mutex.lock().await;
        let pending_dirty = *self.control.pending_dirty_mask.lock();
        let effective_mask = (mask | pending_dirty).without(ChangeMask::USERS);
        if effective_mask.is_empty() {
            // 纯管理面用户变更不触达数据面状态机，也不产生路由重建或网关日志广播。
            return;
        }
        let is_full_reload = effective_mask.contains(ChangeMask::FULL_RELOAD);
        let need_mcp =
            is_full_reload || effective_mask.intersects(ChangeMask::MCP | ChangeMask::SERVICES);
        let prefetched = if need_mcp {
            galax_mcp::openapi::prefetch_openapi(&config_arc).await
        } else {
            PrefetchedOpenapi::new()
        };
        let discovered = self.control.discovered_services.load_full();
        let base_routes_count = config_arc.routes.len();

        let need_route = is_full_reload
            || effective_mask.intersects(
                ChangeMask::ROUTES
                    | ChangeMask::GLOBAL_PLUGINS
                    | ChangeMask::SERVICES
                    | ChangeMask::MCP,
            );
        let need_tls = is_full_reload || effective_mask.contains(ChangeMask::TLS);
        let need_lb = is_full_reload || effective_mask.contains(ChangeMask::SERVICES);

        let lb_configs = if need_lb {
            Some(extract_lb_configs(&config_arc))
        } else {
            None
        };

        let prev = self.engine.state.load_full();
        let global_plugins_unchanged = prev.base_config.global_plugins == config_arc.global_plugins;
        let config_for_build = config_arc.clone();
        let discovered_for_build = discovered.clone();
        let default_paths_owned = self.control.default_cert_paths.clone();
        let instance_cache = self.control.plugin_instance_cache.clone();
        let global_timeouts = prev.global_timeouts.clone();
        let lb_registry = self.engine.lb_registry.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_rebuild_state_selective(SelectiveRebuildParams {
                base_config: config_for_build,
                discovered: &discovered_for_build,
                default_cert_paths: default_paths,
                prev: &prev,
                need_route,
                need_tls,
                need_mcp,
                global_plugins_unchanged,
                prefetched: &prefetched,
                instance_cache: &instance_cache,
                global_timeouts: &global_timeouts,
                lb_registry: &lb_registry,
            })
        })
        .await;

        let new_state = match build_result {
            Ok(Ok(state)) => Arc::new(state),
            Ok(Err(e)) => {
                *self.control.pending_dirty_mask.lock() |= effective_mask;
                self.handle_rebuild_failure("动态配置(增量)", &e);
                return;
            }
            Err(e) => {
                *self.control.pending_dirty_mask.lock() |= effective_mask;
                self.handle_rebuild_failure(
                    "动态配置(增量)",
                    &anyhow::anyhow!("重建 state 任务 join 失败: {e}"),
                );
                return;
            }
        };
        let merged_count = new_state.route_registry.route_count() + new_state.dynamic_routes.len();

        if let Some((policies, hc)) = lb_configs {
            self.engine.lb_registry.apply_policies(policies).await;
            self.engine.lb_registry.apply_health_check_configs(hc).await;
        }
        let needs_full_discovery_sync = is_full_reload
            || (effective_mask.contains(ChangeMask::DISCOVERY) && discovery.is_empty());
        let mut discovery_ok = if needs_full_discovery_sync {
            self.sync_discovery_sources(&config_arc).await
        } else {
            true
        };
        self.engine.state.store(new_state.clone());
        let active_services = collect_active_lb_services(
            &new_state.route_registry,
            &self.control.discovered_services.load(),
        );
        self.engine.lb_registry.gc_unused(&active_services);

        {
            let mut dirty = self.control.pending_dirty_mask.lock();
            if needs_full_discovery_sync {
                *dirty = if discovery_ok {
                    ChangeMask::EMPTY
                } else {
                    ChangeMask::DISCOVERY
                };
            } else if !discovery.is_empty() {
                *dirty = ChangeMask::DISCOVERY;
            } else {
                *dirty = ChangeMask::EMPTY;
            }
        }

        drop(_guard);

        self.mark_ready();
        crate::metrics::ROUTES_COUNT.set(merged_count as i64);

        let mut dims: Vec<&str> = Vec::new();
        if need_route {
            dims.push("路由树+插件缓存");
        }
        if need_tls {
            dims.push("TLS证书管理器");
        }
        if need_mcp {
            dims.push("MCP注册表");
        }
        if need_lb {
            dims.push("LB策略+健康检查");
        }
        log::info!(
            "网关增量热更新:重建维度[{}],合并后路由总数 {} (base 显式 {} 条, 自动发现服务 {} 个)",
            dims.join(","),
            merged_count,
            base_routes_count,
            discovered.len(),
        );

        if need_route {
            let active_keys =
                collect_active_plugin_keys(&config_arc.global_plugins, &new_state.route_registry);
            self.control
                .plugin_instance_cache
                .cleanup_orphans(&active_keys);
        }

        if !needs_full_discovery_sync && !discovery.is_empty() {
            discovery_ok = self.apply_discovery_source_events(discovery).await;
            let mut dirty = self.control.pending_dirty_mask.lock();
            if discovery_ok {
                dirty.remove(ChangeMask::DISCOVERY);
            } else {
                *dirty |= ChangeMask::DISCOVERY;
            }
        }
    }

    /// 应用 [`DiscoveryDiff`]：结构化并发构建新增/更新的发现客户端并注入 Composite，
    /// 同步移除已删除的发现源。返回本轮是否全部成功，失败时由调用方登记脏维度重试。
    async fn apply_discovery_source_events(&self, discovery: &DiscoveryDiff) -> bool {
        let _discovery_guard = self.control.discovery_write_lock.lock().await;
        let composite = self.control.discovery.clone();
        let current_config = self.engine.state.load_full().base_config.clone();

        let mut any_failed = false;

        for id in &discovery.deleted {
            let still_configured = current_config
                .discovery_sources
                .iter()
                .any(|source| source.id() == id);
            if still_configured {
                log::info!("发现源 [id={}] 已被更新批次恢复，忽略旧删除事件", id);
                continue;
            }
            let removed = composite.remove_client(id).await;
            log::info!("发现源已删除 [id={}, removed={}]", id, removed);
        }

        if !discovery.upserted.is_empty() {
            let mut join_set = tokio::task::JoinSet::new();
            let shutdown = self.shutdown_token();
            for src in &discovery.upserted {
                let src = src.clone();
                let id = src.id().to_string();
                let child_shutdown = shutdown.clone();
                join_set.spawn(async move {
                    tokio::select! {
                        res = build_discovery_client_from_config(&src) => (id, src, res),
                        _ = child_shutdown.cancelled() => (
                            id,
                            src,
                            Err(anyhow::anyhow!("收到停机信号，发现客户端构建已取消")),
                        ),
                    }
                });
            }

            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((id, src, Ok(client))) => {
                        match self
                            .engine
                            .state
                            .load_full()
                            .base_config
                            .discovery_sources
                            .iter()
                            .find(|s| s.id() == id)
                        {
                            Some(current) if current == &src => {
                                log::info!("发现源已新增/更新 [id={}]", id);
                                composite.add_client(client).await;
                            }
                            Some(_) => log::info!(
                                "发现源 [id={}] 在构建期间已被更新，已忽略旧版本构建",
                                id
                            ),
                            None => {
                                log::info!("发现源 [id={}] 在构建期间已被移除，已忽略该变更", id)
                            }
                        }
                    }
                    Ok((id, _, Err(e))) => {
                        any_failed = true;
                        log::error!("构造发现客户端失败 [id={:?}]: {:?}", id, e);
                    }
                    Err(e) => {
                        any_failed = true;
                        log::error!("发现客户端构建任务异常退出: {:?}", e);
                    }
                }
            }
        }

        if any_failed {
            *self.control.last_synced_discovery.lock() = None;
            false
        } else {
            let discovery_sources = self
                .engine
                .state
                .load_full()
                .base_config
                .discovery_sources
                .clone();
            *self.control.last_synced_discovery.lock() = Some(discovery_sources);
            true
        }
    }

    /// 全量替换服务发现衍生的服务名集合。
    ///
    /// 由于动态发现兜底路由已与显式路由树分离，服务上下线只需 O(N) 重建轻量 `dynamic_routes`
    /// 映射并浅拷贝替换 `GatewayState`，彻底避免主路由树与插件缓存的冷路径抖动。
    pub async fn replace_discovered_services(&self, services: HashSet<String>) -> bool {
        let _guard = self.control.state_mutex.lock().await;
        let valid_services = validate_discovered_services(services);
        let prev = self.engine.state.load_full();
        let base = prev.base_config.clone();
        let base_routes_count = base.routes.len();
        let global_timeouts = prev.global_timeouts.clone();
        let global_plugin_chain = prev.global_plugin_chain.clone();
        let lb_registry = self.engine.lb_registry.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let dynamic_routes = build_dynamic_routes(
                &base,
                &valid_services,
                &global_plugin_chain,
                &global_timeouts,
                &lb_registry,
            );
            (valid_services, dynamic_routes)
        })
        .await;
        let (valid_services, dynamic_routes) = match build_result {
            Ok(result) => result,
            Err(error) => {
                let error = anyhow::anyhow!("服务发现动态路由重建任务 join 失败: {error}");
                self.handle_rebuild_failure("服务发现路由", &error);
                return false;
            }
        };
        let discovered_count = valid_services.len();
        let dynamic_routes = Arc::new(dynamic_routes);
        let mut next_state = (*prev).clone();
        next_state.dynamic_routes = dynamic_routes;
        let new_state = Arc::new(next_state);
        let merged_count = new_state.route_registry.route_count() + new_state.dynamic_routes.len();

        self.control
            .discovered_services
            .store(Arc::new(valid_services));
        self.engine.state.store(new_state.clone());
        let active_services = collect_active_lb_services(
            &new_state.route_registry,
            &self.control.discovered_services.load(),
        );
        self.engine.lb_registry.gc_unused(&active_services);

        drop(_guard);

        self.handle_rebuild_success(merged_count, base_routes_count, discovered_count);
        true
    }

    fn handle_rebuild_failure(&self, context: &str, err: &anyhow::Error) {
        let prev = self
            .control
            .rebuild_fail_count
            .fetch_add(1, Ordering::Relaxed);
        crate::metrics::CONFIG_REBUILD_FAILURES.inc();
        log::error!(
            "应用{}失败:重建 RouteRegistry 失败,保留旧状态(累计失败 {} -> {}): {:?}",
            context,
            prev,
            prev + 1,
            err
        );
    }

    fn handle_rebuild_success(
        &self,
        merged_count: usize,
        base_routes_count: usize,
        discovered_count: usize,
    ) {
        self.mark_ready();
        crate::metrics::ROUTES_COUNT.set(merged_count as i64);
        {
            let state = self.engine.state.load();
            let base = &state.base_config;
            let active_keys =
                collect_active_plugin_keys(&base.global_plugins, &state.route_registry);
            self.control
                .plugin_instance_cache
                .cleanup_orphans(&active_keys);
        }
        log::info!(
            "配置热更新成功:路由总数 {}，base 显式 {} 条, 自动发现服务共 {} 个, 实际生成兜底路由 {} 条",
            merged_count,
            base_routes_count,
            discovered_count,
            merged_count.saturating_sub(base_routes_count)
        );
    }
}

/// 收集当前路由表与发现列表中全部仍在使用的微服务名称集合，供 LB 注册表回收已下线服务。
fn collect_active_lb_services(
    route_registry: &RouteRegistry<CompiledRoute>,
    discovered: &HashSet<ServiceName>,
) -> HashSet<String> {
    let mut active = HashSet::with_capacity(discovered.len() + route_registry.route_count());
    for service_name in discovered {
        active.insert(service_name.as_str().to_string());
    }
    for entry in route_registry.entries().values() {
        if let UpstreamTarget::LoadBalance { service_name, .. } = &entry.route.target {
            active.insert(service_name.clone());
        }
    }
    active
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
