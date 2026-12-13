use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};

use galax_lb::LoadBalancerRegistry;
use galax_model::{RuntimeConfig, ServiceName};
use galax_router::{RouteEntry, RouteRegistry};

use super::{
    PluginInstanceCache, PrefetchedOpenapi, build_compiled_route_registry, build_dynamic_routes,
    build_global_plugin_chain, collect_explicit_routes, preparse_direct_target,
    resolve_compiled_lb,
};
use crate::engine::{CompiledRoute, GatewayGeneration, GatewayGenerationRuntime, RouteExecutor};
use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};

/// 基于给定的 base 配置与 discovered 服务名集合,构建完整数据面快照。
///
/// `prefetched` 为锁外预取的远程 OpenAPI 解析结果(见 [`galax_mcp::openapi::prefetch_openapi`]),
/// 持锁构建期间不再发起网络请求。
pub(crate) struct FullBuildParams<'a> {
    pub base_config: Arc<RuntimeConfig>,
    pub discovered: &'a HashSet<ServiceName>,
    pub default_cert_paths: Option<(&'a str, &'a str)>,
    pub prefetched: &'a PrefetchedOpenapi,
    pub instance_cache: &'a PluginInstanceCache,
    pub global_timeouts: &'a GlobalTimeouts,
    pub lb_registry: &'a LoadBalancerRegistry,
    pub runtime: Arc<GatewayGenerationRuntime>,
}

pub(crate) fn try_build_state(params: FullBuildParams<'_>) -> Result<(GatewayGeneration, usize)> {
    let FullBuildParams {
        base_config,
        discovered,
        default_cert_paths,
        prefetched,
        instance_cache,
        global_timeouts,
        lb_registry,
        runtime,
    } = params;
    let base = base_config.as_ref();
    let registry = build_compiled_route_registry(
        base,
        instance_cache,
        global_timeouts,
        lb_registry,
        None,
        false,
        false,
    )?;
    let global_plugin_chain = build_global_plugin_chain(&base.global_plugins, instance_cache)?;
    let dynamic_routes = build_dynamic_routes(
        base,
        discovered,
        &global_plugin_chain,
        global_timeouts,
        lb_registry,
        None,
    );
    let merged_count = registry.route_count() + dynamic_routes.len();

    // 初始化证书与域名管理器
    let tls_cert_manager = crate::tls::TlsCertificateManager::new(
        &base.certificates,
        &base.domains,
        default_cert_paths,
    )?;

    Ok((
        GatewayGeneration {
            generation_id: 1,
            runtime,
            route_registry: Arc::new(registry),
            dynamic_routes: Arc::new(dynamic_routes),
            global_plugin_chain,
            tls_cert_manager: Arc::new(tls_cert_manager),
            mcp: Arc::new(galax_mcp::McpGatewaySnapshot::build(
                &base.mcp,
                &base.services,
                &base.mcp_services,
                prefetched,
            )),
            base_config,
            global_timeouts: global_timeouts.clone(),
            applied_local_revision: 0,
        },
        merged_count,
    ))
}

/// 选择性状态重建的配置与维度范围参数。
pub(crate) struct SelectiveRebuildParams<'a> {
    pub base_config: Arc<RuntimeConfig>,
    pub discovered: &'a HashSet<ServiceName>,
    pub default_cert_paths: Option<(&'a str, &'a str)>,
    pub prev: &'a GatewayGeneration,
    pub need_route: bool,
    pub need_tls: bool,
    pub need_mcp: bool,
    pub global_plugins_unchanged: bool,
    pub prefetched: &'a PrefetchedOpenapi,
    pub instance_cache: &'a PluginInstanceCache,
    pub global_timeouts: &'a GlobalTimeouts,
    pub lb_registry: &'a LoadBalancerRegistry,
}

/// 按 [`ChangeMask`](galax_config::ChangeMask) 细粒度选择性重建 state。
pub(crate) fn try_rebuild_state_selective(
    params: SelectiveRebuildParams<'_>,
) -> Result<GatewayGeneration> {
    let SelectiveRebuildParams {
        base_config,
        discovered,
        default_cert_paths,
        prev,
        need_route,
        need_tls,
        need_mcp,
        global_plugins_unchanged,
        prefetched,
        instance_cache,
        global_timeouts,
        lb_registry,
    } = params;
    let base = base_config.as_ref();
    let recompile_all_payloads = service_timeouts_changed(prev.base_config.as_ref(), base);
    let (route_registry, dynamic_routes, global_plugin_chain) = if need_route {
        let registry = Arc::new(build_compiled_route_registry(
            base,
            instance_cache,
            global_timeouts,
            lb_registry,
            Some(&prev.route_registry),
            global_plugins_unchanged,
            recompile_all_payloads,
        )?);
        let global_chain = if global_plugins_unchanged {
            prev.global_plugin_chain.clone()
        } else {
            build_global_plugin_chain(&base.global_plugins, instance_cache)?
        };
        let dyn_routes = Arc::new(build_dynamic_routes(
            base,
            discovered,
            &global_chain,
            global_timeouts,
            lb_registry,
            Some(prev.dynamic_routes.as_ref()),
        ));
        (registry, dyn_routes, global_chain)
    } else {
        (
            prev.route_registry.clone(),
            prev.dynamic_routes.clone(),
            prev.global_plugin_chain.clone(),
        )
    };
    let tls_cert_manager = if need_tls {
        Arc::new(prev.tls_cert_manager.rebuild_incremental(
            &base.certificates,
            &base.domains,
            default_cert_paths,
        )?)
    } else {
        prev.tls_cert_manager.clone()
    };
    let mcp = if need_mcp {
        Arc::new(galax_mcp::McpGatewaySnapshot::build(
            &base.mcp,
            &base.services,
            &base.mcp_services,
            prefetched,
        ))
    } else {
        prev.mcp.clone()
    };
    Ok(GatewayGeneration {
        generation_id: prev.generation_id.saturating_add(1),
        runtime: prev.runtime.clone(),
        route_registry,
        dynamic_routes,
        global_plugin_chain,
        tls_cert_manager,
        mcp,
        base_config,
        global_timeouts: global_timeouts.clone(),
        applied_local_revision: prev.applied_local_revision,
    })
}

/// 判断服务级超时配置是否发生变化。
///
/// `CompiledRoute` 会在控制面缓存服务级超时，因此即使路由定义未变化，只要服务超时变化，
/// 就必须重新编译显式路由载荷，否则运行态会继续使用旧超时并产生配置漂移。
fn service_timeouts_changed(prev: &RuntimeConfig, next: &RuntimeConfig) -> bool {
    for (name, old_service) in &prev.services {
        match next.services.get(name) {
            Some(new_service) if old_service.timeout == new_service.timeout => {}
            _ => return true,
        }
    }

    next.services.iter().any(|(name, new_service)| {
        !prev.services.contains_key(name) && new_service.timeout.is_some()
    })
}

/// 使用新全局超时基线重建完整路由执行快照。
///
/// 该函数只做纯内存编译，可由控制面投递到阻塞线程池执行；输入旧快照与输出新快照
/// 都通过引用计数共享，避免在异步工作线程中执行路由编译。
pub(crate) fn rebuild_state_with_timeouts(
    current: Arc<GatewayGeneration>,
    new_global: GlobalTimeouts,
) -> Result<GatewayGeneration> {
    let base = current.base_config.clone();
    let lb_registry = current.runtime.lb_registry.as_ref();
    let explicit_routes = collect_explicit_routes(&base);
    let rebuilt_registry = RouteRegistry::with_payload(explicit_routes, |route| {
        let old_entry = current.route_registry.entries().get(&route.id);
        let plugins = old_entry
            .map(|entry| entry.data.plugins.clone())
            .unwrap_or_else(|| current.global_plugin_chain.clone());
        let metrics = old_entry
            .map(|entry| entry.data.metrics.clone())
            .unwrap_or_default();
        Ok(CompiledRoute {
            executor: RouteExecutor::for_target(&route.target),
            plugins,
            peer_policy: PrecomputedPeerPolicy::from_route(route, &base.services, &new_global),
            lb: resolve_compiled_lb(route, &base.services, lb_registry),
            route_label: Arc::from(route.id.as_str()),
            direct_target: preparse_direct_target(route),
            metrics,
        })
    })
    .context("重建全局超时路由快照失败")?;

    let mut dynamic_routes = HashMap::with_capacity(current.dynamic_routes.len());
    for (service, entry) in current.dynamic_routes.iter() {
        dynamic_routes.insert(
            service.clone(),
            Arc::new(RouteEntry {
                route: entry.route.clone(),
                data: CompiledRoute {
                    executor: entry.data.executor,
                    plugins: entry.data.plugins.clone(),
                    peer_policy: PrecomputedPeerPolicy::from_route(
                        &entry.route,
                        &base.services,
                        &new_global,
                    ),
                    lb: resolve_compiled_lb(&entry.route, &base.services, lb_registry),
                    route_label: entry.data.route_label.clone(),
                    direct_target: entry.data.direct_target.clone(),
                    metrics: entry.data.metrics.clone(),
                },
            }),
        );
    }

    Ok(GatewayGeneration {
        generation_id: current.generation_id.saturating_add(1),
        runtime: current.runtime.clone(),
        route_registry: Arc::new(rebuilt_registry),
        dynamic_routes: Arc::new(dynamic_routes),
        global_plugin_chain: current.global_plugin_chain.clone(),
        tls_cert_manager: current.tls_cert_manager.clone(),
        mcp: current.mcp.clone(),
        base_config: base,
        global_timeouts: new_global,
        applied_local_revision: current.applied_local_revision,
    })
}
