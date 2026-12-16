use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;

use galax_lb::LoadBalancerRegistry;
use galax_model::{RuntimeConfig, ServiceName};

use super::{
    DynamicRoutesParams, PluginCacheStaged, PluginInstanceCache, PolicySlotTable,
    PrefetchedOpenapi, RouteBuildContext, build_compiled_route_registry, build_dynamic_routes,
    build_global_plugin_chain,
};
use crate::engine::{
    ControlConfigSnapshot, DefaultPeerPolicies, GatewayGeneration, GatewayGenerationRuntime,
};
use crate::proxy::timeout::GlobalTimeouts;

/// 锁外编译产物：封装待发布的不可变代际快照与待原子提交的插件派生暂存集。
pub(crate) struct CompiledGeneration {
    pub generation: GatewayGeneration,
    pub staged_plugins: PluginCacheStaged,
}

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

pub(crate) fn try_build_state(params: FullBuildParams<'_>) -> Result<(CompiledGeneration, usize)> {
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
    let mut policy_slots = PolicySlotTable::default();
    let mut staged_plugins = PluginCacheStaged::default();
    let mut build_ctx = RouteBuildContext {
        instance_cache,
        staged_plugins: &mut staged_plugins,
        policy_slots: Some(&mut policy_slots),
    };
    let route_registry = build_compiled_route_registry(base, &mut build_ctx, None, false)?;
    let global_plugin_chain =
        build_global_plugin_chain(&base.global_plugins, instance_cache, &mut staged_plugins)?;
    let dynamic_routes = build_dynamic_routes(DynamicRoutesParams {
        route_registry: &route_registry,
        services: &base.services,
        discovered,
        global_plugin_chain: &global_plugin_chain,
        prev_dynamic_routes: None,
        policy_slots: Some(&mut policy_slots),
    });
    let service_policies = policy_slots.ensure_and_build_service_policies(
        &base.services,
        discovered,
        lb_registry,
        global_timeouts,
    );
    let route_timeout_policies =
        policy_slots.build_route_timeout_policies(&service_policies, global_timeouts);
    let default_peer_policies = DefaultPeerPolicies::from_global(global_timeouts);
    let merged_count = route_registry.route_count() + dynamic_routes.len();

    // 初始化证书与域名管理器
    let tls_cert_manager = crate::tls::TlsCertificateManager::new(
        &base.certificates,
        &base.domains,
        default_cert_paths,
    )?;

    Ok((
        CompiledGeneration {
            generation: GatewayGeneration {
                generation_id: 1,
                runtime,
                policy_slots: Arc::new(policy_slots),
                route_registry,
                dynamic_routes: Arc::new(dynamic_routes),
                service_policies,
                route_timeout_policies,
                default_peer_policies,
                global_plugin_chain,
                tls_cert_manager: Arc::new(tls_cert_manager),
                mcp: Arc::new(galax_mcp::McpGatewaySnapshot::build(
                    &base.mcp,
                    &base.services,
                    &base.mcp_services,
                    prefetched,
                )),
                control_meta: Arc::new(ControlConfigSnapshot::from_runtime_config(base)),
                global_timeouts: global_timeouts.clone(),
                applied_local_revision: 0,
            },
            staged_plugins,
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
    pub need_lb: bool,
    pub need_tls: bool,
    pub need_mcp: bool,
    pub global_plugins_unchanged: bool,
    pub prefetched: &'a PrefetchedOpenapi,
    pub instance_cache: &'a PluginInstanceCache,
    pub global_timeouts: &'a GlobalTimeouts,
    pub lb_registry: &'a LoadBalancerRegistry,
}

/// 按 [`ChangeMask`](galax_config::ChangeMask) 细粒度选择性重建 state。
///
/// 全程基于不可变前置快照与局部草稿纯计算，绝不原地修改跨代际共享状态；
/// 若路由超时槽位空洞超过压缩阈值且触发路由重建，则从空槽位表执行紧凑重排。
pub(crate) fn try_rebuild_state_selective(
    params: SelectiveRebuildParams<'_>,
) -> Result<CompiledGeneration> {
    let SelectiveRebuildParams {
        base_config,
        discovered,
        default_cert_paths,
        prev,
        need_route,
        need_lb,
        need_tls,
        need_mcp,
        global_plugins_unchanged,
        prefetched,
        instance_cache,
        global_timeouts,
        lb_registry,
    } = params;
    let base = base_config.as_ref();
    let compact_slots = need_route && prev.policy_slots.should_compact();
    let mut policy_slots = if compact_slots {
        log::info!(
            "路由超时槽位空洞占比超过压缩阈值，触发紧凑重排 (原槽位数: {})",
            prev.policy_slots.route_timeout_count()
        );
        PolicySlotTable::default()
    } else {
        (*prev.policy_slots).clone()
    };
    let mut staged_plugins = PluginCacheStaged::default();
    let route_registry = if need_route {
        let mut build_ctx = RouteBuildContext {
            instance_cache,
            staged_plugins: &mut staged_plugins,
            policy_slots: Some(&mut policy_slots),
        };
        let prev_for_route = (!compact_slots).then_some(&prev.route_registry);
        build_compiled_route_registry(
            base,
            &mut build_ctx,
            prev_for_route,
            global_plugins_unchanged && !compact_slots,
        )?
    } else {
        prev.route_registry.clone()
    };
    let global_plugin_chain = if !need_route || global_plugins_unchanged {
        prev.global_plugin_chain.clone()
    } else {
        build_global_plugin_chain(&base.global_plugins, instance_cache, &mut staged_plugins)?
    };
    let dynamic_routes = if need_route || need_lb {
        Arc::new(build_dynamic_routes(DynamicRoutesParams {
            route_registry: &route_registry,
            services: &base.services,
            discovered,
            global_plugin_chain: &global_plugin_chain,
            prev_dynamic_routes: Some(prev.dynamic_routes.as_ref()),
            policy_slots: Some(&mut policy_slots),
        }))
    } else {
        prev.dynamic_routes.clone()
    };
    let service_policies =
        if compact_slots || need_lb || prev.service_policies.len() < policy_slots.service_count() {
            policy_slots.ensure_and_build_service_policies(
                &base.services,
                discovered,
                lb_registry,
                global_timeouts,
            )
        } else {
            prev.service_policies.clone()
        };
    let route_timeout_policies = if compact_slots
        || need_lb
        || need_route
        || prev.route_timeout_policies.len() < policy_slots.route_timeout_count()
    {
        policy_slots.build_route_timeout_policies(&service_policies, global_timeouts)
    } else {
        prev.route_timeout_policies.clone()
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
    let next_policy_slots = if !need_route && !need_lb && !compact_slots {
        prev.policy_slots.clone()
    } else {
        Arc::new(policy_slots)
    };
    Ok(CompiledGeneration {
        generation: GatewayGeneration {
            generation_id: prev.generation_id.saturating_add(1),
            runtime: prev.runtime.clone(),
            policy_slots: next_policy_slots,
            route_registry,
            dynamic_routes,
            service_policies,
            route_timeout_policies,
            default_peer_policies: prev.default_peer_policies.clone(),
            global_plugin_chain,
            tls_cert_manager,
            mcp,
            control_meta: Arc::new(ControlConfigSnapshot::from_runtime_config(base)),
            global_timeouts: global_timeouts.clone(),
            applied_local_revision: prev.applied_local_revision,
        },
        staged_plugins,
    })
}

/// 使用新全局超时基线重建服务与默认 Peer 策略快照，无需触发显式/动态路由重编译。
pub(crate) fn rebuild_state_with_timeouts(
    current: Arc<GatewayGeneration>,
    new_global: GlobalTimeouts,
) -> Result<GatewayGeneration> {
    let control_meta = current.control_meta.clone();
    let lb_registry = current.runtime.lb_registry.as_ref();
    let policy_slots = current.policy_slots.as_ref();
    let service_policies = policy_slots.build_service_policies_readonly(
        &control_meta.services,
        lb_registry,
        &new_global,
    );
    let route_timeout_policies =
        policy_slots.build_route_timeout_policies(&service_policies, &new_global);

    Ok(GatewayGeneration {
        generation_id: current.generation_id.saturating_add(1),
        runtime: current.runtime.clone(),
        policy_slots: current.policy_slots.clone(),
        route_registry: current.route_registry.clone(),
        dynamic_routes: current.dynamic_routes.clone(),
        service_policies,
        route_timeout_policies,
        default_peer_policies: DefaultPeerPolicies::from_global(&new_global),
        global_plugin_chain: current.global_plugin_chain.clone(),
        tls_cert_manager: current.tls_cert_manager.clone(),
        mcp: current.mcp.clone(),
        control_meta,
        global_timeouts: new_global,
        applied_local_revision: current.applied_local_revision,
    })
}
