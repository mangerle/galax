//! 路由表与兜底发现路由编译器：负责增量差异比对、插件流水线装配与直连目标预解析。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};

use galax_grpc_transcode::{CompiledTranscodeBinding, GrpcTranscodeRegistry, to_router_pattern};
use galax_model::{
    PluginDefinition, Predicates, RouteDefinition, RuntimeConfig, ServiceConfig, ServiceName,
    StaticMountMode, UpstreamTarget, static_alias_prefix_segments,
};
use galax_plugin::{CompiledPluginPipeline, GatewayPlugin, PluginPipelineLayout};
use galax_router::{Route, RouteEntry, RouteRegistry};

use super::super::generation::GRPC_ROUTE_ID_PREFIX;
use super::super::{CompiledRoute, CompiledTarget, CompiledUpstream, MCP_ROUTE_ID, ServiceSlot};
use super::plugin_cache::{
    PluginCacheGcPlan, PluginCacheStaged, PluginChain, PluginInstanceCache,
    resolve_global_plugin_list,
};
use super::policy_slots::PolicySlotTable;
use super::route_fingerprint::{
    plugin_defs_fingerprint, route_definition_fingerprint, route_fingerprint_from_route,
};
use crate::grpc_transcode::GrpcStreamCodecFactory;
use crate::mcp::McpRouteHandler;
use crate::proxy::dns::parse_direct_target;
use crate::proxy::protocol::StreamCodecFactory;
use crate::proxy::retry::CompiledRetryPolicy;
use crate::proxy::static_files::StaticRouteHandler;
use crate::static_site::StaticSiteRuntime;

/// 路由编译上下文（收敛插件缓存、事务暂存区与可变槽位草稿，隔离锁外编译副作用）。
pub(crate) struct RouteBuildContext<'a> {
    pub instance_cache: &'a PluginInstanceCache,
    pub staged_plugins: &'a mut PluginCacheStaged,
    pub policy_slots: Option<&'a mut PolicySlotTable>,
    pub static_sites: &'a HashMap<String, Arc<StaticSiteRuntime>>,
    /// 当前代际的 gRPC 转码注册表；若存在则展开为标准主路由条目，自动挂载全局插件与槽位。
    pub grpc_transcode: Option<&'a GrpcTranscodeRegistry>,
}

/// 动态发现兜底路由构建参数对象。
pub(crate) struct DynamicRoutesParams<'a> {
    pub route_registry: &'a RouteRegistry<CompiledRoute>,
    pub services: &'a BTreeMap<String, ServiceConfig>,
    pub discovered: &'a HashSet<ServiceName>,
    pub global_plugin_chain: &'a PluginChain,
    pub prev_dynamic_routes: Option<&'a HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>>,
    pub policy_slots: Option<&'a mut PolicySlotTable>,
}

/// 编译期预解析静态路由的 alias 挂载前缀段数。
///
/// 模型校验保证同一路由的所有 path 断言具有一致的前缀段数；这里取首个非空模式计算，
/// 非静态路由或 `root` 语义返回 `None`（数据面不做隐式路径裁剪）。
fn static_alias_segments_for_route(route: &Route) -> Option<usize> {
    if !matches!(route.target, UpstreamTarget::Static { .. })
        || route.static_mount != Some(StaticMountMode::Alias)
    {
        return None;
    }
    let paths = route.predicates.path.as_deref()?;
    paths
        .iter()
        .find(|pattern| !pattern.trim().is_empty())
        .map(|pattern| static_alias_prefix_segments(pattern))
}

/// 编译期将网络上游目标转换为强类型 [`CompiledUpstream`]（排除非网络目标）。
fn compile_network_upstream(
    target: &UpstreamTarget,
    service_slot: Option<ServiceSlot>,
) -> Option<CompiledUpstream> {
    match target {
        UpstreamTarget::LoadBalance {
            is_tls, protocol, ..
        } => Some(CompiledUpstream::LoadBalance {
            service_slot,
            is_tls: *is_tls,
            protocol: *protocol,
        }),
        UpstreamTarget::Direct {
            host,
            is_tls,
            protocol,
        } => Some(CompiledUpstream::Direct {
            target: parse_direct_target(host, *is_tls),
            is_tls: *is_tls,
            protocol: *protocol,
        }),
        UpstreamTarget::Mcp | UpstreamTarget::Static { .. } => None,
    }
}

/// 将已编译的 gRPC 转码绑定展开为标准 `RouteDefinition` 与预编译绑定映射，
/// 使用稳定语义键（服务名 + HTTP 方法 + 路径模板）作为合成路由 ID，避免增删中间条目导致全体 ID 漂移。
fn build_grpc_transcode_routes(
    registry: Option<&GrpcTranscodeRegistry>,
) -> (
    Vec<RouteDefinition>,
    HashMap<String, CompiledTranscodeBinding>,
) {
    let Some(reg) = registry else {
        return (Vec::new(), HashMap::new());
    };
    if reg.is_empty() {
        return (Vec::new(), HashMap::new());
    }
    let mut defs = Vec::with_capacity(reg.len());
    let mut bindings = HashMap::with_capacity(reg.len());
    for compiled in reg.iter_compiled() {
        let b = compiled.binding.as_ref();
        let id = format!(
            "{GRPC_ROUTE_ID_PREFIX}{}:{}:{}",
            b.service_id, b.http_method, b.path_template
        );
        defs.push(RouteDefinition {
            id: id.clone(),
            uri: b.upstream.clone(),
            order: 0,
            predicates: Predicates {
                method: Some(vec![b.http_method.clone()]),
                path: Some(vec![to_router_pattern(&b.path_template)]),
                ..Default::default()
            },
            plugins: Vec::new(),
            strip_prefix: None,
            strip_index: None,
            timeout: None,
            retry: None,
            static_mount: None,
        });
        bindings.insert(id, compiled.clone());
    }
    (defs, bindings)
}

/// 构造唯一的一条 MCP catch-all 路由定义（仅当启用了至少一个 `mcp_services` 时）。
pub(crate) fn build_mcp_catchall_route(base: &RuntimeConfig) -> Option<RouteDefinition> {
    if base.mcp_services.is_empty() {
        return None;
    }
    let mut paths = vec![format!("{}/**", base.mcp.path_prefix)];
    for svc in &base.mcp_services {
        if let Some(ref bp) = svc.base_path {
            let bp_trimmed = bp.trim_end_matches('/');
            if !bp_trimmed.is_empty() {
                paths.push(format!("{}/**", bp_trimmed));
            }
        }
    }
    Some(RouteDefinition {
        id: MCP_ROUTE_ID.to_string(),
        uri: "mcp://".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(paths),
            ..Default::default()
        },
        plugins: base.mcp.plugins.clone(),
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
    })
}

/// 惰性初始化全局插件列表，避免在路由编译闭包中使用 `expect`。
fn get_or_init_global_plugins<'a>(
    global_list_opt: &'a mut Option<Vec<(Arc<dyn GatewayPlugin>, i32)>>,
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
    staged_plugins: &mut PluginCacheStaged,
) -> Result<&'a [(Arc<dyn GatewayPlugin>, i32)]> {
    if global_list_opt.is_none() {
        let built = resolve_global_plugin_list(global_plugins, instance_cache, staged_plugins)?;
        *global_list_opt = Some(built);
    }
    Ok(global_list_opt.as_deref().unwrap_or(&[]))
}

/// 单轮路由表编译期间复用的可变上下文，消除闭包多参平铺。
type PipelineLayoutBucket = Vec<(Vec<PluginDefinition>, Arc<PluginPipelineLayout>)>;
type PipelineLayoutCache = HashMap<u64, PipelineLayoutBucket>;

struct RouteCompileState<'a> {
    base: &'a RuntimeConfig,
    prev: Option<&'a Arc<RouteRegistry<CompiledRoute>>>,
    global_plugins_unchanged: bool,
    instance_cache: &'a PluginInstanceCache,
    staged_plugins: &'a mut PluginCacheStaged,
    policy_slots: Option<&'a mut PolicySlotTable>,
    global_list_opt: Option<Vec<(Arc<dyn GatewayPlugin>, i32)>>,
    shared_global_chain_opt: Option<PluginChain>,
    /// 当前代际编译的静态站点运行视图映射，供 `static://` 路由绑定。
    static_sites: &'a HashMap<String, Arc<StaticSiteRuntime>>,
    /// 合成 gRPC 转码路由 ID 到流式协议工厂的映射，编译期直接挂入 `CompiledTarget::Proxy`。
    grpc_codecs: &'a HashMap<String, Arc<dyn StreamCodecFactory>>,
    /// 插件流水线布局 interning 表：指纹 -> (规范化插件定义, 共享布局)。
    ///
    /// 相同插件定义组合的路由共享阶段布局骨架与插件名摘要，仅保留各自独立的插件实例；
    /// 单轮编译结束即释放，不长期占用配置定义副本。
    pipeline_layouts: PipelineLayoutCache,
}

impl RouteCompileState<'_> {
    /// 编译单条路由的插件流水线、策略槽位与指标缓存。
    fn compile_route(
        &mut self,
        route: &Arc<Route>,
    ) -> std::result::Result<CompiledRoute, Box<dyn std::error::Error + Send + Sync>> {
        let plugins = self.resolve_route_plugins(route)?;
        let metrics = self
            .prev
            .and_then(|prev_reg| prev_reg.get_entry(route.id.as_ref()))
            .map(|old| old.payload.metrics.clone())
            .unwrap_or_default();
        let definition_fingerprint = route_fingerprint_from_route(route);
        let service_slot = match (&route.target, self.policy_slots.as_deref_mut()) {
            (UpstreamTarget::LoadBalance { service_name, .. }, Some(slots)) => {
                Some(slots.register_service(service_name))
            }
            _ => None,
        };
        let timeout_slot = match (route.timeout.as_ref(), self.policy_slots.as_deref_mut()) {
            (Some(tc), Some(slots)) => {
                Some(slots.register_route_timeout(&route.id, service_slot, tc))
            }
            (None, Some(slots)) => {
                slots.clear_route_timeout(route.id.as_ref());
                None
            }
            _ => None,
        };
        let target = if let Some(codec) = self.grpc_codecs.get(route.id.as_ref()).cloned() {
            let upstream =
                compile_network_upstream(&route.target, service_slot).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "gRPC 转码路由 [{}] 的上游目标必须为网络服务或直连地址",
                            route.id
                        ),
                    )
                })?;
            CompiledTarget::Proxy {
                upstream,
                codec: Some(codec),
            }
        } else {
            match &route.target {
                UpstreamTarget::Static { site_id } => {
                    let site = self.static_sites.get(site_id).ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("路由 [{}] 引用的静态站点 [{}] 不存在", route.id, site_id),
                        )
                    })?;
                    CompiledTarget::Local(Arc::new(StaticRouteHandler::new(
                        Arc::from(site.id()),
                        static_alias_segments_for_route(route),
                    )))
                }
                UpstreamTarget::Mcp => CompiledTarget::Hybrid(Arc::new(McpRouteHandler)),
                UpstreamTarget::LoadBalance { .. } | UpstreamTarget::Direct { .. } => {
                    let upstream = compile_network_upstream(&route.target, service_slot)
                        .ok_or_else(|| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                format!("路由 [{}] 无法编译为网络上游目标", route.id),
                            )
                        })?;
                    CompiledTarget::Proxy {
                        upstream,
                        codec: None,
                    }
                }
            }
        };
        Ok(CompiledRoute {
            target,
            plugins,
            timeout_slot,
            retry_policy: route.retry.as_ref().map(CompiledRetryPolicy::from_config),
            metrics,
            definition_fingerprint,
        })
    }

    /// 复用旧路由流水线或与全局插件按优先级合并编译。
    fn resolve_route_plugins(&mut self, route: &Route) -> Result<PluginChain> {
        if self.global_plugins_unchanged
            && let Some(prev_reg) = self.prev
            && let Some(old_entry) = prev_reg.get_entry(route.id.as_ref())
            && old_entry.route.plugins == route.plugins
        {
            return Ok(old_entry.payload.plugins.clone());
        }
        if route.plugins.is_empty() {
            if let Some(ref chain) = self.shared_global_chain_opt {
                return Ok(chain.clone());
            }
            let global_list = get_or_init_global_plugins(
                &mut self.global_list_opt,
                &self.base.global_plugins,
                self.instance_cache,
                self.staged_plugins,
            )?;
            let mut sorted = global_list.to_vec();
            sorted.sort_by_key(|item| item.1);
            let ordered: Vec<Arc<dyn GatewayPlugin>> =
                sorted.into_iter().map(|item| item.0).collect();
            let chain = Arc::new(CompiledPluginPipeline::from_plugins(ordered));
            self.shared_global_chain_opt = Some(chain.clone());
            return Ok(chain);
        }

        let global_list = get_or_init_global_plugins(
            &mut self.global_list_opt,
            &self.base.global_plugins,
            self.instance_cache,
            self.staged_plugins,
        )?;
        let mut merged_list = global_list.to_vec();
        for (idx, def) in route.plugins.iter().enumerate() {
            let plugin = self
                .instance_cache
                .resolve_staged(self.staged_plugins, &route.id, idx, def)
                .with_context(|| {
                    format!("路由 [id={}] 插件 [name={}] 构建失败", route.id, def.name)
                })?;
            merged_list.push((plugin, def.order));
        }
        merged_list.sort_by_key(|item| item.1);
        let ordered_plugins: Vec<Arc<dyn GatewayPlugin>> =
            merged_list.into_iter().map(|item| item.0).collect();
        // 规范化插件定义序列（全局在前、路由在后，按 order 稳定排序）用于布局 interning。
        let mut merged_defs: Vec<&PluginDefinition> =
            Vec::with_capacity(self.base.global_plugins.len() + route.plugins.len());
        merged_defs.extend(self.base.global_plugins.iter());
        merged_defs.extend(route.plugins.iter());
        merged_defs.sort_by_key(|def| def.order);
        let layout = self.resolve_pipeline_layout(&merged_defs, &ordered_plugins);
        Ok(Arc::new(CompiledPluginPipeline::from_layout(
            ordered_plugins,
            layout,
        )))
    }

    /// 查找或编译并缓存可共享的插件流水线布局。
    fn resolve_pipeline_layout(
        &mut self,
        merged_defs: &[&PluginDefinition],
        ordered_plugins: &[Arc<dyn GatewayPlugin>],
    ) -> Arc<PluginPipelineLayout> {
        let fingerprint = plugin_defs_fingerprint(merged_defs);
        let bucket = self.pipeline_layouts.entry(fingerprint).or_default();
        for (cached_defs, layout) in bucket.iter() {
            if cached_defs.len() == merged_defs.len()
                && cached_defs
                    .iter()
                    .zip(merged_defs.iter())
                    .all(|(cached, current)| cached == *current)
            {
                return Arc::clone(layout);
            }
        }
        let layout = Arc::new(PluginPipelineLayout::compile(ordered_plugins));
        bucket.push((
            merged_defs.iter().map(|def| (*def).clone()).collect(),
            Arc::clone(&layout),
        ));
        layout
    }
}

/// 抽取增量路由增删差异列表，避免全量比对逻辑与编译驱动杂糅。
fn collect_incremental_route_diff(
    base: &RuntimeConfig,
    mcp_route: Option<&RouteDefinition>,
    grpc_routes: &[RouteDefinition],
    grpc_codecs: &HashMap<String, Arc<dyn StreamCodecFactory>>,
    prev_reg: &RouteRegistry<CompiledRoute>,
    static_sites: &HashMap<String, Arc<StaticSiteRuntime>>,
) -> (Vec<RouteDefinition>, Vec<String>) {
    let total = base.routes.len() + usize::from(mcp_route.is_some()) + grpc_routes.len();
    let mut new_ids = HashSet::with_capacity(total);
    let mut upserts = Vec::new();
    for def in base
        .routes
        .iter()
        .chain(mcp_route)
        .chain(grpc_routes.iter())
    {
        new_ids.insert(def.id.as_str());
        let fingerprint = route_definition_fingerprint(def);
        let unchanged = prev_reg.get_entry(def.id.as_str()).is_some_and(|old| {
            let local_target_valid = match &old.route.target {
                UpstreamTarget::Static { site_id } => static_sites.contains_key(site_id.as_str()),
                _ => true,
            };
            // 若该路由对应流式协议工厂（如 gRPC 转码），比对绑定指针确保热更新必然重绑定。
            let stream_codec_same = match (
                old.payload.target.stream_codec(),
                grpc_codecs.get(def.id.as_str()),
            ) {
                (Some(prev_c), Some(next_c)) => prev_c.same_binding(next_c.as_ref()),
                (None, None) => true,
                _ => false,
            };
            local_target_valid
                && stream_codec_same
                && old.payload.definition_fingerprint == fingerprint
        });
        if !unchanged {
            upserts.push(def.clone());
        }
    }
    let removals = prev_reg
        .iter_entries()
        .map(|(id, _)| id)
        .filter(|id| !new_ids.contains(id.as_ref()))
        .map(|id| id.to_string())
        .collect();
    (upserts, removals)
}

/// 编译期路由注册表产物：路由注册表本体与对应的增量插件缓存 GC 计划。
pub(crate) struct CompiledRouteRegistry {
    pub registry: Arc<RouteRegistry<CompiledRoute>>,
    pub plugin_gc: PluginCacheGcPlan,
}

/// 构建编译期固化路由注册表 [`RouteRegistry<CompiledRoute>`]：
/// 在控制面构建阶段直接把每条路由的预分桶插件流水线、协议执行器与直连目标挂到路由节点；
/// 增量模式下仅克隆发生变更的路由条目，若无增删改则直接复用旧 `Arc<RouteRegistry<CompiledRoute>>`，
/// 并随产物返回增量插件缓存 GC 作用域计划，避免提交期全量扫描路由表。
pub(crate) fn build_compiled_route_registry(
    base: &RuntimeConfig,
    build_ctx: &mut RouteBuildContext<'_>,
    prev: Option<&Arc<RouteRegistry<CompiledRoute>>>,
    global_plugins_unchanged: bool,
) -> Result<CompiledRouteRegistry> {
    let mcp_route = build_mcp_catchall_route(base);
    let (grpc_routes, grpc_bindings) = build_grpc_transcode_routes(build_ctx.grpc_transcode);
    let grpc_codecs: HashMap<String, Arc<dyn StreamCodecFactory>> = grpc_bindings
        .into_iter()
        .map(|(id, binding)| {
            (
                id,
                Arc::new(GrpcStreamCodecFactory::new(binding)) as Arc<dyn StreamCodecFactory>,
            )
        })
        .collect();

    if global_plugins_unchanged && let Some(prev_reg) = prev {
        let (upserts, removals) = collect_incremental_route_diff(
            base,
            mcp_route.as_ref(),
            &grpc_routes,
            &grpc_codecs,
            prev_reg,
            build_ctx.static_sites,
        );
        if upserts.is_empty() && removals.is_empty() {
            return Ok(CompiledRouteRegistry {
                registry: Arc::clone(prev_reg),
                plugin_gc: PluginCacheGcPlan::None,
            });
        }
        if let Some(slots) = build_ctx.policy_slots.as_deref_mut() {
            for id in &removals {
                slots.clear_route_timeout(id);
            }
        }
        let plugin_gc = PluginCacheGcPlan::scoped(&upserts, &removals);
        let mut state = RouteCompileState {
            base,
            prev,
            global_plugins_unchanged,
            instance_cache: build_ctx.instance_cache,
            staged_plugins: build_ctx.staged_plugins,
            policy_slots: build_ctx.policy_slots.as_deref_mut(),
            global_list_opt: None,
            shared_global_chain_opt: None,
            static_sites: build_ctx.static_sites,
            grpc_codecs: &grpc_codecs,
            pipeline_layouts: HashMap::new(),
        };
        return prev_reg
            .apply_route_changes_with(upserts, &removals, |route| state.compile_route(route))
            .map(|registry| CompiledRouteRegistry {
                registry: Arc::new(registry),
                plugin_gc,
            })
            .context("增量重建路由注册表失败");
    }

    let mut state = RouteCompileState {
        base,
        prev,
        global_plugins_unchanged,
        instance_cache: build_ctx.instance_cache,
        staged_plugins: build_ctx.staged_plugins,
        policy_slots: build_ctx.policy_slots.as_deref_mut(),
        global_list_opt: None,
        shared_global_chain_opt: None,
        static_sites: build_ctx.static_sites,
        grpc_codecs: &grpc_codecs,
        pipeline_layouts: HashMap::new(),
    };
    RouteRegistry::with_payload_refs(
        base.routes
            .iter()
            .chain(mcp_route.as_ref())
            .chain(grpc_routes.iter()),
        |route| state.compile_route(route),
    )
    .map(|registry| CompiledRouteRegistry {
        registry: Arc::new(registry),
        plugin_gc: PluginCacheGcPlan::Full,
    })
    .context("构建路由注册表失败")
}

/// 收集显式路由引用的全部负载均衡服务名，供代际级 LB 回收索引复用。
///
/// 仅在显式路由注册表构建/变更时执行一次全量提取，发现与超时等高频提交直接复用
/// 预计算索引，避免每次提交遍历十万/百万级路由表。
pub(crate) fn collect_explicit_lb_services(
    registry: &RouteRegistry<CompiledRoute>,
) -> Arc<HashSet<String>> {
    let mut services = HashSet::with_capacity(registry.route_count().min(1024));
    for (_, entry) in registry.iter_entries() {
        if let UpstreamTarget::LoadBalance { service_name, .. } = &entry.route.target {
            services.insert(service_name.clone());
        }
    }
    Arc::new(services)
}

/// 构建自动发现兜底路由映射（`service_name -> Arc<RouteEntry<CompiledRoute>>`），与显式路由树分离，
/// 保证高频微服务上下线不会触发显式路由树与插件缓存重建；同名路由直接复用旧条目的
/// [`RouteMetricCache`](crate::metrics::RouteMetricCache) 避免指标槽位反复冷启动。
pub(crate) fn build_dynamic_routes(
    params: DynamicRoutesParams<'_>,
) -> HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>> {
    let DynamicRoutesParams {
        route_registry,
        services,
        discovered,
        global_plugin_chain,
        prev_dynamic_routes,
        mut policy_slots,
    } = params;
    if discovered.is_empty() {
        return HashMap::new();
    }
    let mut dynamic_routes = HashMap::with_capacity(discovered.len());

    for svc in discovered {
        let service_cfg = services.get(svc.as_str());
        let (protocol, tls) = service_cfg.map(|s| (s.protocol, s.tls)).unwrap_or_default();
        let target = UpstreamTarget::LoadBalance {
            service_name: svc.as_str().to_string(),
            is_tls: tls,
            protocol,
        };
        let target_uri = format!("{}{}", target.to_uri_prefix(), svc.as_str());
        if route_registry.contains_uri(target_uri.as_str()) {
            continue;
        }
        let def = RouteDefinition {
            id: format!("dynamic-{}-route", svc.as_str()),
            uri: target_uri,
            order: i32::MAX,
            predicates: Predicates {
                path: Some(vec![format!("/{}/**", svc.as_str())]),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: Some(1),
            strip_index: None,
            timeout: None,
            retry: None,
            static_mount: None,
        };
        let route = Arc::new(Route::from(def));
        let metrics = prev_dynamic_routes
            .and_then(|prev| prev.get(svc))
            .map(|entry| entry.payload.metrics.clone())
            .unwrap_or_default();
        let service_slot = policy_slots
            .as_deref_mut()
            .map(|slots| slots.register_service(svc.as_str()));
        dynamic_routes.insert(
            svc.clone(),
            Arc::new(RouteEntry {
                route: route.clone(),
                payload: CompiledRoute {
                    target: CompiledTarget::Proxy {
                        upstream: CompiledUpstream::LoadBalance {
                            service_slot,
                            is_tls: tls,
                            protocol,
                        },
                        codec: None,
                    },
                    plugins: global_plugin_chain.clone(),
                    timeout_slot: None,
                    retry_policy: None,
                    metrics,
                    definition_fingerprint: route_fingerprint_from_route(&route),
                },
            }),
        );
    }
    dynamic_routes
}
