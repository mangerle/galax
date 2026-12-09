use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;

use galax_common::{ChangeMask, DiscoveryDiff, DynamicConfig, HealthCheckConfig, LbPolicy};
use galax_discovery::build_discovery_client_from_config;
use galax_router::{RouteRegistry, UpstreamTarget};

use super::{
    Gateway, GatewayState, PrefetchedOpenapi, SelectiveRebuildParams, collect_active_plugin_keys,
    prefetch_mcp_openapi, try_build_state, try_rebuild_state_selective,
};

type LbConfigMaps = (
    HashMap<String, LbPolicy>,
    HashMap<String, Option<HealthCheckConfig>>,
);

/// 从动态配置中提取服务级负载均衡策略与健康检查配置映射。
fn extract_lb_configs(config: &DynamicConfig) -> LbConfigMaps {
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
        self.state.rcu(|current| {
            let mut new_services = current.mcp_registry.services_map().clone();
            if let Some(runtime) = new_services.get(service_id) {
                let mut new_runtime = (**runtime).clone();
                new_runtime.update_tools(pairs.clone());
                new_services.insert(service_id.to_string(), Arc::new(new_runtime));
                let new_registry = galax_mcp::McpRegistry::new_from_map(new_services);
                updated = true;
                Arc::new(GatewayState {
                    route_registry: current.route_registry.clone(),
                    plugin_cache: current.plugin_cache.clone(),
                    tls_cert_manager: current.tls_cert_manager.clone(),
                    mcp_registry: Arc::new(new_registry),
                    mcp_custom_paths: current.mcp_custom_paths.clone(),
                    mcp_path_prefix: current.mcp_path_prefix.clone(),
                    mcp_sse_endpoint_mode: current.mcp_sse_endpoint_mode,
                })
            } else {
                current.clone()
            }
        });
        updated
    }

    /// 应用动态配置 (全量重构)。
    ///
    /// 返回 `Ok(())` 表示 state 已切换;`Err` 表示构建失败、旧 state 保留。
    pub async fn apply_dynamic(&self, config: DynamicConfig) -> Result<()> {
        let prefetched = prefetch_mcp_openapi(&config).await;
        let _guard = self.control.state_mutex.lock().await;
        let discovered = self.control.discovered_services.load_full();
        let base_routes_count = config.routes.len();
        let config_arc = Arc::new(config);
        let (new_policies, hc_configs) = extract_lb_configs(&config_arc);

        let config_for_build = config_arc.clone();
        let default_paths_owned = self.control.default_cert_paths.clone();
        let discovered_for_build = discovered.clone();
        let instance_cache = self.control.plugin_instance_cache.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_build_state(
                &config_for_build,
                &discovered_for_build,
                default_paths,
                &prefetched,
                &instance_cache,
            )
        })
        .await;

        let (new_state, merged_count) = match build_result {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                self.handle_rebuild_failure("动态配置", &e);
                return Err(e);
            }
            Err(e) => {
                let err = anyhow::anyhow!("重建 state 任务 join 失败: {e}");
                self.handle_rebuild_failure("动态配置", &err);
                return Err(err);
            }
        };

        self.base_config.store(config_arc);
        self.lb_registry.apply_policies(new_policies).await;
        self.lb_registry
            .apply_health_check_configs(hc_configs)
            .await;
        self.sync_discovery_sources().await;
        let active_services = collect_active_lb_services(&new_state.route_registry, &discovered);
        self.state.store(Arc::new(new_state));
        self.lb_registry.gc_unused(&active_services);

        drop(_guard);

        self.handle_rebuild_success(merged_count, base_routes_count, discovered.len());
        Ok(())
    }

    /// 锁外调用方使用的发现源同步入口:先拿 `state_mutex` 再执行 [`Self::sync_discovery_sources`]。
    pub async fn sync_discovery_sources_safe(&self) {
        let _guard = self.control.state_mutex.lock().await;
        self.sync_discovery_sources().await;
    }

    /// 把 `base_config` 的发现源全量同步到 Composite（调用方必须已持有 `state_mutex`）。
    pub async fn sync_discovery_sources(&self) {
        let composite = &self.control.discovery;
        let config = self.base_config.load_full();
        {
            let last = self.control.last_synced_discovery.lock();
            if last
                .as_ref()
                .is_some_and(|prev| *prev == config.discovery_sources)
            {
                return;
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
                set.spawn(async move {
                    let id = src.id().to_string();
                    match build_discovery_client_from_config(&src).await {
                        Ok(client) => (id, Ok(client)),
                        Err(e) => (id, Err(e)),
                    }
                });
            }
            while let Some(res) = set.join_next().await {
                match res {
                    Ok((id, Ok(client))) => {
                        log::info!("发现源已加入 [id={}]", id);
                        composite.add_client(client).await;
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
    }

    /// 按 [`ChangeMask`] 细粒度增量应用配置变更（零深拷贝消费 `Arc<DynamicConfig>`）。
    pub async fn apply_config_events(
        &self,
        config_arc: Arc<DynamicConfig>,
        mask: ChangeMask,
        discovery: &DiscoveryDiff,
    ) {
        let is_full_reload = mask.contains(ChangeMask::FULL_RELOAD);
        let need_mcp = is_full_reload || mask.contains(ChangeMask::MCP);
        let prefetched = if need_mcp {
            prefetch_mcp_openapi(&config_arc).await
        } else {
            PrefetchedOpenapi::new()
        };
        let _guard = self.control.state_mutex.lock().await;
        let discovered = self.control.discovered_services.load_full();
        let base_routes_count = config_arc.routes.len();

        let need_route = is_full_reload
            || mask.intersects(
                ChangeMask::ROUTES
                    | ChangeMask::GLOBAL_PLUGINS
                    | ChangeMask::SERVICES
                    | ChangeMask::MCP,
            );
        let need_tls = is_full_reload || mask.contains(ChangeMask::TLS);
        let need_lb = is_full_reload || mask.contains(ChangeMask::SERVICES);

        let lb_configs = if need_lb {
            Some(extract_lb_configs(&config_arc))
        } else {
            None
        };

        let prev = self.state.load_full();
        let global_plugins_unchanged =
            self.base_config.load().global_plugins == config_arc.global_plugins;
        let config_for_build = config_arc.clone();
        let discovered_for_build = discovered.clone();
        let default_paths_owned = self.control.default_cert_paths.clone();
        let instance_cache = self.control.plugin_instance_cache.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_rebuild_state_selective(SelectiveRebuildParams {
                base: &config_for_build,
                discovered: &discovered_for_build,
                default_cert_paths: default_paths,
                prev: &prev,
                need_route,
                need_tls,
                need_mcp,
                global_plugins_unchanged,
                prefetched: &prefetched,
                instance_cache: &instance_cache,
            })
        })
        .await;

        let new_state = match build_result {
            Ok(Ok(state)) => Arc::new(state),
            Ok(Err(e)) => {
                self.handle_rebuild_failure("动态配置(增量)", &e);
                return;
            }
            Err(e) => {
                self.handle_rebuild_failure(
                    "动态配置(增量)",
                    &anyhow::anyhow!("重建 state 任务 join 失败: {e}"),
                );
                return;
            }
        };

        let merged_count = new_state.route_registry.routes().len();

        self.base_config.store(config_arc.clone());
        if let Some((policies, hc)) = lb_configs {
            self.lb_registry.apply_policies(policies).await;
            self.lb_registry.apply_health_check_configs(hc).await;
        }
        if is_full_reload {
            self.sync_discovery_sources().await;
        }
        self.state.store(new_state.clone());
        let active_services = collect_active_lb_services(
            &new_state.route_registry,
            &self.control.discovered_services.load(),
        );
        self.lb_registry.gc_unused(&active_services);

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

        if !is_full_reload && !discovery.is_empty() {
            self.apply_discovery_source_events(discovery).await;
        }
    }

    /// 应用 [`DiscoveryDiff`]：结构化并发构建新增/更新的发现客户端并注入 Composite，
    /// 同步移除已删除的发现源。
    async fn apply_discovery_source_events(&self, discovery: &DiscoveryDiff) {
        let composite = self.control.discovery.clone();

        let mut any_failed = false;

        for id in &discovery.deleted {
            let removed = composite.remove_client(id).await;
            log::info!("发现源已删除 [id={}, removed={}]", id, removed);
        }

        if !discovery.upserted.is_empty() {
            let mut join_set = tokio::task::JoinSet::new();
            let shutdown = self.shutdown.clone();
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
                            .base_config
                            .load_full()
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
        } else {
            *self.control.last_synced_discovery.lock() =
                Some(self.base_config.load().discovery_sources.clone());
        }
    }

    /// 全量替换服务发现衍生的服务名集合。
    ///
    /// 服务名集合变更仅影响路由表与路由级插件缓存，不涉及 TLS 证书与 MCP 注册表，
    /// 因此通过选择性重建直接复用旧 `TlsCertificateManager` 与 `McpRegistry`，
    /// 避免周期性服务发现轮询引发证书重载与 MCP OpenAPI 预取抖动。
    pub async fn replace_discovered_services(&self, services: HashSet<String>) -> bool {
        let _guard = self.control.state_mutex.lock().await;
        let base = self.base_config.load_full();
        let prev = self.state.load_full();
        let base_routes_count = base.routes.len();
        let discovered_count = services.len();

        let config_for_build = base.clone();
        let services_for_build = services;
        let services_clone = services_for_build.clone();
        let default_paths_owned = self.control.default_cert_paths.clone();
        let instance_cache = self.control.plugin_instance_cache.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            let empty_prefetched = HashMap::new();
            try_rebuild_state_selective(SelectiveRebuildParams {
                base: &config_for_build,
                discovered: &services_clone,
                default_cert_paths: default_paths,
                prev: &prev,
                need_route: true,
                need_tls: false,
                need_mcp: false,
                global_plugins_unchanged: true,
                prefetched: &empty_prefetched,
                instance_cache: &instance_cache,
            })
        })
        .await;

        let new_state = match build_result {
            Ok(Ok(s)) => Arc::new(s),
            Ok(Err(e)) => {
                self.handle_rebuild_failure("服务发现变更", &e);
                return false;
            }
            Err(e) => {
                self.handle_rebuild_failure(
                    "服务发现变更",
                    &anyhow::anyhow!("重建 state 任务 join 失败: {e}"),
                );
                return false;
            }
        };

        let merged_count = new_state.route_registry.routes().len();
        self.control
            .discovered_services
            .store(Arc::new(services_for_build));
        self.state.store(new_state.clone());
        let active_services = collect_active_lb_services(
            &new_state.route_registry,
            &self.control.discovered_services.load(),
        );
        self.lb_registry.gc_unused(&active_services);

        drop(_guard);

        let active_keys =
            collect_active_plugin_keys(&base.global_plugins, &new_state.route_registry);
        self.control
            .plugin_instance_cache
            .cleanup_orphans(&active_keys);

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
            let state = self.state.load();
            let base = self.base_config.load();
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
    route_registry: &RouteRegistry,
    discovered: &HashSet<String>,
) -> HashSet<String> {
    let mut active = discovered.clone();
    for route in route_registry.routes().values() {
        if let UpstreamTarget::LoadBalance { service_name, .. } = &route.target {
            active.insert(service_name.clone());
        }
    }
    active
}
