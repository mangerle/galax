use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;

use galax_common::{HealthCheckConfig, LbPolicy, RuntimeConfig, ServiceName};
use galax_config::{ChangeMask, DiscoveryDiff};
use galax_router::{RouteRegistry, UpstreamTarget};

use super::{
    CompiledRoute, Gateway, PrefetchedOpenapi, SelectiveRebuildParams, build_dynamic_routes,
    collect_active_plugin_keys, try_build_state, try_rebuild_state_selective,
};

mod discovery;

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
