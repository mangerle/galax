use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};

use galax_common::{RuntimeConfig, ServiceName};
use galax_lb::LoadBalancerRegistry;
use galax_router::{RouteEntry, RouteRegistry};

use super::{
    PluginInstanceCache, PrefetchedOpenapi, build_compiled_route_registry, build_dynamic_routes,
    build_global_plugin_chain, collect_explicit_routes, preparse_direct_target,
    resolve_compiled_lb,
};
use crate::engine::{CompiledRoute, GatewayState};
use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};

/// 基于给定的 base 配置与 discovered 服务名集合,构建完整数据面快照。
///
/// `prefetched` 为锁外预取的远程 OpenAPI 解析结果(见 [`galax_mcp::openapi::prefetch_openapi`]),
/// 持锁构建期间不再发起网络请求。
pub(crate) fn try_build_state(
    base_config: Arc<RuntimeConfig>,
    discovered: &HashSet<ServiceName>,
    default_cert_paths: Option<(&str, &str)>,
    prefetched: &PrefetchedOpenapi,
    instance_cache: &PluginInstanceCache,
    global_timeouts: &GlobalTimeouts,
    lb_registry: &LoadBalancerRegistry,
) -> Result<(GatewayState, usize)> {
    let base = base_config.as_ref();
    let registry = build_compiled_route_registry(
        base,
        instance_cache,
        global_timeouts,
        lb_registry,
        None,
        false,
    )?;
    let global_plugin_chain = build_global_plugin_chain(&base.global_plugins, instance_cache)?;
    let dynamic_routes = build_dynamic_routes(
        base,
        discovered,
        &global_plugin_chain,
        global_timeouts,
        lb_registry,
    );
    let merged_count = registry.route_count() + dynamic_routes.len();

    // 初始化证书与域名管理器
    let tls_cert_manager = crate::tls::TlsCertificateManager::new(
        &base.certificates,
        &base.domains,
        default_cert_paths,
    )?;

    Ok((
        GatewayState {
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
        },
        merged_count,
    ))
}

/// 选择性状态重建的配置与维度范围参数。
pub(crate) struct SelectiveRebuildParams<'a> {
    pub base_config: Arc<RuntimeConfig>,
    pub discovered: &'a HashSet<ServiceName>,
    pub default_cert_paths: Option<(&'a str, &'a str)>,
    pub prev: &'a GatewayState,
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
) -> Result<GatewayState> {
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
    let (route_registry, dynamic_routes, global_plugin_chain) = if need_route {
        let registry = Arc::new(build_compiled_route_registry(
            base,
            instance_cache,
            global_timeouts,
            lb_registry,
            Some(&prev.route_registry),
            global_plugins_unchanged,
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
    Ok(GatewayState {
        route_registry,
        dynamic_routes,
        global_plugin_chain,
        tls_cert_manager,
        mcp,
        base_config,
        global_timeouts: global_timeouts.clone(),
    })
}

/// 使用新全局超时基线重建完整路由执行快照。
///
/// 该函数只做纯内存编译，可由控制面投递到阻塞线程池执行；输入旧快照与输出新快照
/// 都通过引用计数共享，避免在异步工作线程中执行路由编译。
pub(crate) fn rebuild_state_with_timeouts(
    current: Arc<GatewayState>,
    new_global: GlobalTimeouts,
    lb_registry: &LoadBalancerRegistry,
) -> Result<GatewayState> {
    let base = current.base_config.clone();
    let explicit_routes = collect_explicit_routes(&base);
    let rebuilt_registry = RouteRegistry::with_payload(explicit_routes, |route| {
        let plugins = current
            .route_registry
            .entries()
            .get(&route.id)
            .map(|entry| entry.data.plugins.clone())
            .unwrap_or_else(|| current.global_plugin_chain.clone());
        Ok(CompiledRoute {
            plugins,
            peer_policy: PrecomputedPeerPolicy::from_route(route, &base.services, &new_global),
            lb: resolve_compiled_lb(route, lb_registry),
            route_label: Arc::from(route.id.as_str()),
            direct_target: preparse_direct_target(route),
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
                    plugins: entry.data.plugins.clone(),
                    peer_policy: PrecomputedPeerPolicy::from_route(
                        &entry.route,
                        &base.services,
                        &new_global,
                    ),
                    lb: resolve_compiled_lb(&entry.route, lb_registry),
                    route_label: entry.data.route_label.clone(),
                    direct_target: entry.data.direct_target.clone(),
                },
            }),
        );
    }

    Ok(GatewayState {
        route_registry: Arc::new(rebuilt_registry),
        dynamic_routes: Arc::new(dynamic_routes),
        global_plugin_chain: current.global_plugin_chain.clone(),
        tls_cert_manager: current.tls_cert_manager.clone(),
        mcp: current.mcp.clone(),
        base_config: base,
        global_timeouts: new_global,
    })
}
