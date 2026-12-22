use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::anyhow;
use galax_config::ChangeMask;
use galax_grpc_transcode::GrpcTranscodeRegistry;
use galax_lb::LoadBalancerRegistry;
use galax_mcp::McpGatewaySnapshot;
use galax_model::{RuntimeConfig, ServiceName};

use super::super::build_error::BuildError;
use super::{
    DynamicRoutesParams, PluginCacheGcPlan, PluginCacheStaged, PluginInstanceCache,
    PolicySlotTable, PrefetchedOpenapi, RouteBuildContext, build_compiled_route_registry,
    build_dynamic_routes, build_global_plugin_chain, collect_explicit_lb_services,
};
use crate::engine::coordinator::RebuildPlan;
use crate::engine::{
    ControlConfigSnapshot, DefaultPeerPolicies, GatewayGeneration, GatewayGenerationRuntime,
    GenerationParts, GenerationPatch, PolicySnapshot, RouteSnapshot, RouteSnapshotParts,
};
use crate::l4::L4Snapshot;
use crate::proxy::timeout::GlobalTimeouts;
use crate::static_site::{StaticSiteRuntime, compile_static_sites};
use crate::tls::TlsCertificateManager;

/// 锁外增量编译产物：待应用到基础代际的代际补丁与待原子提交的插件派生暂存集。
///
/// # 设计原理（Why）
/// 编译阶段只产出“变更了哪些维度”的 [`GenerationPatch`]，最终代际由提交阶段基于
/// 锁内复核通过的基础快照统一 `derive` 生成：代际编号递增、未变维度继承与本地修订号
/// 写入收敛到单一提交点，避免编译产物携带半成品快照在并发冲突时产生字段漂移。
pub(crate) struct CompiledGeneration {
    pub patch: GenerationPatch,
    /// L4 独立通道新快照（仅本次 L4 维度有变更时为 `Some`）
    pub l4_snapshot: Option<Arc<L4Snapshot>>,
    /// ACME HTTP-01 独立通道新表（仅本次 TLS/ACME 维度有变更时为 `Some`）
    pub acme_challenges: Option<Arc<HashMap<String, String>>>,
    pub staged_plugins: PluginCacheStaged,
    pub plugin_gc: PluginCacheGcPlan,
}

/// 首次完整构建产物：初始运行代际、独立 L4/ACME 通道快照与待提交插件暂存集。
pub(crate) struct InitialGeneration {
    pub generation: GatewayGeneration,
    pub l4_snapshot: Arc<L4Snapshot>,
    pub acme_challenges: Arc<HashMap<String, String>>,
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

pub(crate) fn try_build_state(
    params: FullBuildParams<'_>,
) -> Result<(InitialGeneration, usize), BuildError> {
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
    let static_sites = Arc::new(compile_static_sites(base).map_err(BuildError::from_static_sites)?);
    let grpc_transcode = Arc::new(
        GrpcTranscodeRegistry::compile(&base.grpc_transcode_services).map_err(|err| {
            BuildError::generic(anyhow::anyhow!("编译 gRPC 自动转码注册表失败: {err}"))
        })?,
    );
    let mut build_ctx = RouteBuildContext {
        instance_cache,
        staged_plugins: &mut staged_plugins,
        policy_slots: Some(&mut policy_slots),
        static_sites: static_sites.as_ref(),
        grpc_transcode: Some(grpc_transcode.as_ref()),
    };
    let route_registry = build_compiled_route_registry(base, &mut build_ctx, None, false)
        .map_err(BuildError::from_route_registry)?
        .registry;
    let global_plugin_chain =
        build_global_plugin_chain(&base.global_plugins, instance_cache, &mut staged_plugins)
            .map_err(BuildError::generic)?;
    let dynamic_routes = build_dynamic_routes(DynamicRoutesParams {
        route_registry: &route_registry,
        services: &base.services,
        discovered,
        global_plugin_chain: &global_plugin_chain,
        prev_dynamic_routes: None,
        policy_slots: Some(&mut policy_slots),
    });
    let service_policies = policy_slots
        .ensure_and_build_service_policies(&base.services, discovered, lb_registry, global_timeouts)
        .map_err(BuildError::generic)?;
    let route_timeout_policies =
        policy_slots.build_route_timeout_policies(&service_policies, global_timeouts);
    let default_peer_policies = DefaultPeerPolicies::from_global(global_timeouts);
    let merged_count = route_registry.route_count() + dynamic_routes.len();

    // 初始化证书与域名管理器（ACME HTTP-01 挑战表作为独立轻量视图发布）
    let tls_cert_manager =
        TlsCertificateManager::new(&base.certificates, &base.domains, default_cert_paths)
            .map_err(BuildError::generic)?;
    let acme_challenges = Arc::new(
        base.acme_http_challenges
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    );

    let route_lb_services = collect_explicit_lb_services(&route_registry);
    let routes = RouteSnapshot::new(RouteSnapshotParts {
        registry: route_registry,
        dynamic_routes: Arc::new(dynamic_routes),
        global_plugin_chain,
        static_sites,
        route_lb_services,
    });
    let policies = PolicySnapshot::new(
        Arc::new(policy_slots),
        service_policies,
        route_timeout_policies,
        default_peer_policies,
        global_timeouts.clone(),
    );
    let l4_snapshot = Arc::new(L4Snapshot::compile_with_registry(
        &base.l4_routes,
        Some(lb_registry),
        global_timeouts.connect,
    ));
    let generation = GatewayGeneration::initial(
        runtime,
        GenerationParts {
            routes,
            policies,
            tls_cert_manager: Arc::new(tls_cert_manager),
            mcp: Arc::new(McpGatewaySnapshot::build(
                &base.mcp,
                &base.services,
                &base.mcp_services,
                prefetched,
            )),
            grpc_transcode,
            control_meta: Arc::new(ControlConfigSnapshot::from_runtime_config(base)),
        },
    );
    Ok((
        InitialGeneration {
            generation,
            l4_snapshot,
            acme_challenges,
            staged_plugins,
        },
        merged_count,
    ))
}

/// 选择性状态重建的配置与维度范围参数。
pub(crate) struct SelectiveRebuildParams<'a> {
    pub base_config: Arc<RuntimeConfig>,
    pub change_mask: ChangeMask,
    pub discovered: &'a HashSet<ServiceName>,
    pub default_cert_paths: Option<(&'a str, &'a str)>,
    pub prev: &'a GatewayGeneration,
    pub plan: RebuildPlan,
    pub prefetched: &'a PrefetchedOpenapi,
    pub instance_cache: &'a PluginInstanceCache,
    pub global_timeouts: &'a GlobalTimeouts,
    pub lb_registry: &'a LoadBalancerRegistry,
}

/// 路由层编译期间的可变草稿状态（收敛多参数传递）。
struct RouteLayerDraft<'a> {
    policy_slots: &'a mut PolicySlotTable,
    staged_plugins: &'a mut PluginCacheStaged,
    compact_slots: bool,
}

/// 路由与插件子快照重建结果。
struct RebuiltRouteLayer {
    routes: RouteSnapshot,
    grpc_transcode: Arc<GrpcTranscodeRegistry>,
    plugin_gc: PluginCacheGcPlan,
}

fn rebuild_static_sites(
    base: &RuntimeConfig,
    prev: &GatewayGeneration,
    change_mask: ChangeMask,
) -> Result<Arc<HashMap<String, Arc<StaticSiteRuntime>>>, BuildError> {
    let static_sites_changed = change_mask
        .intersects(ChangeMask::STATIC_SITES | ChangeMask::FULL_RELOAD)
        && prev.control_meta().static_sites.as_ref() != &base.static_sites;
    if static_sites_changed {
        Ok(Arc::new(
            compile_static_sites(base).map_err(BuildError::from_static_sites)?,
        ))
    } else {
        Ok(Arc::clone(prev.static_sites()))
    }
}

fn rebuild_route_layer(
    params: &SelectiveRebuildParams<'_>,
    static_sites: Arc<HashMap<String, Arc<StaticSiteRuntime>>>,
    draft: &mut RouteLayerDraft<'_>,
) -> Result<RebuiltRouteLayer, BuildError> {
    let base = params.base_config.as_ref();
    let prev = params.prev;
    let plan = params.plan;

    let grpc_transcode = if plan.need_grpc_transcode {
        Arc::new(
            GrpcTranscodeRegistry::compile(&base.grpc_transcode_services).map_err(|err| {
                BuildError::generic(anyhow!("编译 gRPC 自动转码注册表失败: {err}"))
            })?,
        )
    } else {
        Arc::clone(prev.grpc_transcode())
    };
    let (route_registry, plugin_gc) = if plan.need_route {
        let mut build_ctx = RouteBuildContext {
            instance_cache: params.instance_cache,
            staged_plugins: draft.staged_plugins,
            policy_slots: Some(draft.policy_slots),
            static_sites: static_sites.as_ref(),
            grpc_transcode: Some(grpc_transcode.as_ref()),
        };
        // 静态站点已与 CompiledRoute 解耦（仅存 site_id），站点变更无需作废全量路由增量复用缓存
        let prev_for_route = (!draft.compact_slots).then_some(prev.route_registry());
        let built = build_compiled_route_registry(
            base,
            &mut build_ctx,
            prev_for_route,
            plan.global_plugins_unchanged && !draft.compact_slots,
        )
        .map_err(BuildError::from_route_registry)?;
        (built.registry, built.plugin_gc)
    } else {
        (prev.route_registry().clone(), PluginCacheGcPlan::None)
    };
    let route_lb_services = if plan.need_route {
        collect_explicit_lb_services(&route_registry)
    } else {
        Arc::clone(prev.route_lb_services())
    };
    let global_plugin_chain = if !plan.need_route || plan.global_plugins_unchanged {
        prev.global_plugin_chain().clone()
    } else {
        build_global_plugin_chain(
            &base.global_plugins,
            params.instance_cache,
            draft.staged_plugins,
        )
        .map_err(BuildError::generic)?
    };
    let dynamic_routes = if plan.need_route || plan.need_lb {
        Arc::new(build_dynamic_routes(DynamicRoutesParams {
            route_registry: &route_registry,
            services: &base.services,
            discovered: params.discovered,
            global_plugin_chain: &global_plugin_chain,
            prev_dynamic_routes: Some(prev.dynamic_routes().as_ref()),
            policy_slots: Some(draft.policy_slots),
        }))
    } else {
        prev.dynamic_routes().clone()
    };
    Ok(RebuiltRouteLayer {
        routes: RouteSnapshot::new(RouteSnapshotParts {
            registry: route_registry,
            dynamic_routes,
            global_plugin_chain,
            static_sites,
            route_lb_services,
        }),
        grpc_transcode,
        plugin_gc,
    })
}

fn rebuild_policy_snapshot(
    params: &SelectiveRebuildParams<'_>,
    mut policy_slots: PolicySlotTable,
    compact_slots: bool,
) -> Result<PolicySnapshot, BuildError> {
    let base = params.base_config.as_ref();
    let prev = params.prev;
    let prev_slots = prev.policy_slots();
    let plan = params.plan;

    let service_policies = if compact_slots
        || plan.need_lb
        || prev.service_policies().len() < policy_slots.service_count()
    {
        policy_slots
            .ensure_and_build_service_policies(
                &base.services,
                params.discovered,
                params.lb_registry,
                params.global_timeouts,
            )
            .map_err(BuildError::generic)?
    } else {
        policy_slots.refresh_service_policy_bindings(prev.service_policies(), params.lb_registry)
    };
    let timeout_slots_changed =
        policy_slots.route_timeout_revision() != prev_slots.route_timeout_revision();
    let route_timeout_policies = if compact_slots
        || plan.need_lb
        || timeout_slots_changed
        || prev.route_timeout_policies().len() < policy_slots.route_timeout_count()
    {
        policy_slots.build_route_timeout_policies(&service_policies, params.global_timeouts)
    } else {
        prev.route_timeout_policies().clone()
    };
    let next_policy_slots = if !plan.need_route && !plan.need_lb && !compact_slots {
        prev.policy_slots().clone()
    } else {
        Arc::new(policy_slots)
    };
    Ok(PolicySnapshot::new(
        next_policy_slots,
        service_policies,
        route_timeout_policies,
        prev.default_peer_policies().clone(),
        params.global_timeouts.clone(),
    ))
}

type AcmeChallengeTable = HashMap<String, String>;

fn rebuild_tls_and_acme(
    params: &SelectiveRebuildParams<'_>,
) -> Result<(Arc<TlsCertificateManager>, Option<Arc<AcmeChallengeTable>>), BuildError> {
    let base = params.base_config.as_ref();
    let prev = params.prev;
    let need_tls = params.plan.need_tls;
    let tls_cert_manager = if need_tls
        && !prev
            .tls_cert_manager()
            .matches_config(&base.certificates, &base.domains)
    {
        Arc::new(
            prev.tls_cert_manager()
                .rebuild_incremental(&base.certificates, &base.domains, params.default_cert_paths)
                .map_err(BuildError::generic)?,
        )
    } else {
        prev.tls_cert_manager().clone()
    };
    let acme_challenges = need_tls.then(|| {
        Arc::new(
            base.acme_http_challenges
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    });
    Ok((tls_cert_manager, acme_challenges))
}

fn rebuild_mcp_snapshot(params: &SelectiveRebuildParams<'_>) -> Arc<McpGatewaySnapshot> {
    let base = params.base_config.as_ref();
    let prev = params.prev;
    if !params.plan.need_mcp {
        return prev.mcp().clone();
    }
    if params
        .change_mask
        .intersects(ChangeMask::MCP | ChangeMask::FULL_RELOAD)
    {
        Arc::new(prev.mcp().build_next(
            &base.mcp,
            &base.services,
            &base.mcp_services,
            params.prefetched,
        ))
    } else {
        Arc::new(
            prev.mcp()
                .with_upstream_configs(&base.services, &base.mcp_services),
        )
    }
}

/// 按 [`ChangeMask`](galax_config::ChangeMask) 细粒度选择性重建 state。
///
/// 全程基于不可变前置快照与局部草稿纯计算，绝不原地修改跨代际共享状态；
/// 若路由超时槽位空洞超过压缩阈值且触发路由重建，则从空槽位表执行紧凑重排。
pub(crate) fn try_rebuild_state_selective(
    params: SelectiveRebuildParams<'_>,
) -> Result<CompiledGeneration, BuildError> {
    let base = params.base_config.as_ref();
    let prev = params.prev;
    let prev_slots = prev.policy_slots();
    let compact_slots =
        params.plan.need_route && prev_slots.should_compact_for(&base.services, params.discovered);
    let static_sites = rebuild_static_sites(base, prev, params.change_mask)?;
    let mut policy_slots = if compact_slots {
        log::info!(
            "路由超时槽位空洞占比超过压缩阈值，触发紧凑重排 (原槽位数: {})",
            prev_slots.route_timeout_count()
        );
        PolicySlotTable::default()
    } else {
        (**prev_slots).clone()
    };

    let mut staged_plugins = PluginCacheStaged::default();
    let mut draft = RouteLayerDraft {
        policy_slots: &mut policy_slots,
        staged_plugins: &mut staged_plugins,
        compact_slots,
    };
    let route_layer = rebuild_route_layer(&params, static_sites, &mut draft)?;
    let policies = rebuild_policy_snapshot(&params, policy_slots, compact_slots)?;
    let (tls_cert_manager, acme_challenges) = rebuild_tls_and_acme(&params)?;
    let mcp = rebuild_mcp_snapshot(&params);
    let l4_snapshot = params.plan.need_l4.then(|| {
        Arc::new(L4Snapshot::compile_with_registry(
            &base.l4_routes,
            Some(params.lb_registry),
            params.global_timeouts.connect,
        ))
    });
    let patch = GenerationPatch::new()
        .with_routes(route_layer.routes)
        .with_policies(policies)
        .with_tls_cert_manager(tls_cert_manager)
        .with_mcp(mcp)
        .with_grpc_transcode(route_layer.grpc_transcode)
        .with_control_meta(Arc::new(ControlConfigSnapshot::selective(
            base,
            prev.control_meta(),
            params.change_mask,
        )));
    Ok(CompiledGeneration {
        patch,
        l4_snapshot,
        acme_challenges,
        staged_plugins,
        plugin_gc: route_layer.plugin_gc,
    })
}

/// 使用新全局超时基线构建策略子快照补丁，无需触发显式/动态路由重编译。
///
/// 返回的 [`GenerationPatch`] 仅替换策略维度，路由表、TLS、MCP 与控制面元信息由
/// [`GatewayGeneration::derive`] 统一继承旧代际。
pub(crate) fn build_timeout_update_patch(
    current: &GatewayGeneration,
    new_global: GlobalTimeouts,
) -> GenerationPatch {
    let lb_registry = current.runtime().lb_registry.as_ref();
    let policy_slots = current.policy_slots();
    let service_policies = policy_slots.rebuild_service_policies_with_timeouts(
        current.service_policies(),
        lb_registry,
        &new_global,
    );
    let route_timeout_policies =
        policy_slots.build_route_timeout_policies(&service_policies, &new_global);
    let policies = PolicySnapshot::new(
        policy_slots.clone(),
        service_policies,
        route_timeout_policies,
        DefaultPeerPolicies::from_global(&new_global),
        new_global,
    );
    GenerationPatch::new().with_policies(policies)
}
