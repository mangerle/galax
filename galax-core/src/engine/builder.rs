use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;

use galax_common::{DynamicConfig, McpServiceConfig};
use galax_lb::{LoadBalancerRegistry, ServiceLoadBalancer};
use galax_plugin::{GatewayPlugin, PluginBuildContext, create_plugin_with_context};
use galax_router::{
    PluginDefinition, Predicates, RouteDefinition, RouteEntry, RouteRegistry, UpstreamTarget,
};

use super::mcp::build_mcp_registry;
use super::{CompiledDirectTarget, CompiledRoute, GatewayState, MCP_ROUTE_ID};
use crate::proxy::proxy_err;
use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};

/// 锁外预取的远程 OpenAPI 解析结果:service_id -> 解析结果。
/// 构建函数持锁执行,期间不得发起网络请求(见 [`super::mcp::prefetch_mcp_openapi`])。
/// 错误用 `String` 而非 `anyhow::Error`:预取结果需整体 Clone(发现变更高频
/// 触发时复用缓存),anyhow::Error 不可 Clone。
pub(crate) type PrefetchedOpenapi =
    HashMap<String, Result<Vec<galax_mcp::openapi::ParsedToolPair>, String>>;

/// 单条路由的插件执行流水线:按阶段预分桶固化的只读共享实例。
pub type PluginChain = Arc<galax_plugin::CompiledPluginPipeline>;

/// 实例级插件缓存:按 (挂载范围, 插件名, args) 键复用插件实例。
///
/// 热更新(配置变更重建插件链)时,配置未变的插件复用旧实例,保留运行期状态
/// (限流桶余量、熔断器 Open/Closed 状态等);同时归属于单个 [`super::Gateway`] 实例,
/// 彻底避免多网关实例并存（如并行测试或嵌入多实例）时互相误清理活跃插件。
#[derive(Clone, Default)]
pub(crate) struct PluginInstanceCache {
    inner: Arc<Mutex<HashMap<String, Arc<dyn GatewayPlugin>>>>,
    context: PluginBuildContext,
}

impl PluginInstanceCache {
    /// 使用显式插件构建上下文创建缓存，供网关注入服务端点解析器等运行期依赖。
    pub(crate) fn with_context(context: PluginBuildContext) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            context,
        }
    }

    pub(crate) fn get_or_create(
        &self,
        scope: &str,
        ordinal: usize,
        def: &PluginDefinition,
    ) -> Result<Arc<dyn GatewayPlugin>> {
        let key = plugin_cache_key_at(scope, ordinal, def);
        let scope_name_prefix = format!("{scope}:{}:#{ordinal}:", def.name);
        let candidate = {
            let guard = self.inner.lock();
            if let Some(existing) = guard.get(&key) {
                return Ok(existing.clone());
            }
            guard
                .keys()
                .find(|k| k.starts_with(&scope_name_prefix))
                .and_then(|old_key| {
                    guard
                        .get(old_key)
                        .cloned()
                        .map(|existing| (old_key.clone(), existing))
                })
        };
        // 锁外执行 try_reconfigure，避免在互斥锁内运行插件反序列化/校验逻辑，且通过 ordinal 隔离同名多实例
        if let Some((old_key, existing)) = candidate
            && existing.try_reconfigure(def.args.as_ref())?
        {
            let mut guard = self.inner.lock();
            if guard
                .get(&old_key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &existing))
            {
                guard.remove(&old_key);
            }
            guard.insert(key, existing.clone());
            log::info!(
                "插件实例已原位热更新配置并保留运行态: scope={}, name={}, ordinal={}",
                scope,
                def.name,
                ordinal
            );
            return Ok(existing);
        }
        // create_plugin 在锁外执行(可能较重),随后双检插入,并发构建时先创建者胜
        let plugin = create_plugin_with_context(def, &self.context)?;
        let mut guard = self.inner.lock();
        let entry = guard.entry(key).or_insert_with(|| plugin.clone());
        Ok(entry.clone())
    }

    /// 清理未在活跃键集合中的孤儿插件实例。
    pub(crate) fn cleanup_orphans(&self, active_keys: &HashSet<String>) {
        let mut guard = self.inner.lock();
        let before = guard.len();
        guard.retain(|key, _| active_keys.contains(key));
        let after = guard.len();
        if before > after {
            log::debug!(
                "插件实例缓存 GC 完成: 清理了 {} 个废弃孤儿实例, 当前保留 {} 个活跃实例",
                before - after,
                after
            );
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().len()
    }
}

/// 生成带作用域内序号的插件实例缓存唯一标识键 (`scope:name:#ordinal:args`)，防止同作用域同名多插件串台。
pub fn plugin_cache_key_at(scope: &str, ordinal: usize, def: &PluginDefinition) -> String {
    format!(
        "{scope}:{}:#{ordinal}:{}",
        def.name,
        def.args
            .as_ref()
            .map(serde_json::Value::to_string)
            .unwrap_or_default()
    )
}

/// 收集当前配置中全局插件与路由插件的活跃缓存键集合
pub fn collect_active_plugin_keys(
    global_plugins: &[PluginDefinition],
    route_registry: &RouteRegistry<CompiledRoute>,
) -> HashSet<String> {
    let mut keys = HashSet::new();
    for (idx, def) in global_plugins.iter().enumerate() {
        keys.insert(plugin_cache_key_at("global", idx, def));
    }
    for (route_id, entry) in route_registry.entries() {
        for (idx, def) in entry.route.plugins.iter().enumerate() {
            keys.insert(plugin_cache_key_at(route_id, idx, def));
        }
    }
    keys
}

/// 解析全局插件定义列表为 `(插件实例, 优先级)` 序列。
fn resolve_global_plugin_list(
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
) -> Result<Vec<(Arc<dyn GatewayPlugin>, i32)>> {
    let mut list = Vec::with_capacity(global_plugins.len());
    for (idx, def) in global_plugins.iter().enumerate() {
        let plugin = instance_cache
            .get_or_create("global", idx, def)
            .with_context(|| format!("全局插件 [name={}] 构建失败", def.name))?;
        list.push((plugin, def.order));
    }
    Ok(list)
}

/// 编译期预解析 `UpstreamTarget::Direct` 为强类型结构，消除热路径 IPv6/端口解析与 `format!`。
pub(crate) fn preparse_direct_target(route: &galax_router::Route) -> Option<CompiledDirectTarget> {
    let UpstreamTarget::Direct { host, is_tls, .. } = &route.target else {
        return None;
    };
    let default_port: u16 = if *is_tls { 443 } else { 80 };
    if let Ok(addr) = host.parse::<std::net::SocketAddr>() {
        return Some(CompiledDirectTarget::SocketAddr(addr));
    }
    let parsed = if host.starts_with('[') {
        if let Some((inner, p)) = host.strip_prefix('[').and_then(|s| s.split_once(']')) {
            if inner.parse::<std::net::Ipv6Addr>().is_err() {
                return Some(CompiledDirectTarget::Invalid(
                    proxy_err::INVALID_IPV6_LITERAL,
                ));
            }
            if p.is_empty() {
                (inner, default_port)
            } else if let Some(port_str) = p.strip_prefix(':') {
                match port_str.parse::<u16>() {
                    Ok(port) => (inner, port),
                    Err(_) => return Some(CompiledDirectTarget::Invalid(proxy_err::INVALID_PORT)),
                }
            } else {
                return Some(CompiledDirectTarget::Invalid(proxy_err::INVALID_PORT));
            }
        } else {
            return Some(CompiledDirectTarget::Invalid(
                proxy_err::INVALID_IPV6_LITERAL,
            ));
        }
    } else if host.parse::<std::net::Ipv6Addr>().is_ok() {
        return Some(CompiledDirectTarget::Invalid(
            proxy_err::INVALID_IPV6_LITERAL,
        ));
    } else {
        match host.rsplit_once(':') {
            Some((d, p)) => match p.parse::<u16>() {
                Ok(port) => (d, port),
                Err(_) => return Some(CompiledDirectTarget::Invalid(proxy_err::INVALID_PORT)),
            },
            None => (host.as_str(), default_port),
        }
    };
    let (domain, port) = parsed;
    Some(CompiledDirectTarget::Domain {
        domain: Arc::from(domain),
        port,
        cache_key: Arc::from(format!("{domain}:{port}")),
    })
}

/// 解析路由对应的预就绪负载均衡器句柄（冷路径一次绑定，热路径零查表）。
pub(crate) fn resolve_compiled_lb(
    route: &galax_router::Route,
    lb_registry: &LoadBalancerRegistry,
) -> Option<Arc<ServiceLoadBalancer>> {
    match &route.target {
        UpstreamTarget::LoadBalance { service_name, .. } => lb_registry.get_ready(service_name),
        _ => None,
    }
}

/// 构建编译期固化路由注册表 [`RouteRegistry<CompiledRoute>`]：
/// 在控制面构建阶段直接把每条路由对应的预分桶插件流水线、预计算超时策略与 LB 句柄挂到路由节点，
/// 彻底消除数据面热路径的二次查表与超时重算。
pub(crate) fn build_compiled_route_registry(
    base: &DynamicConfig,
    instance_cache: &PluginInstanceCache,
    global_timeouts: &GlobalTimeouts,
    lb_registry: &LoadBalancerRegistry,
    prev: Option<&RouteRegistry<CompiledRoute>>,
    global_plugins_unchanged: bool,
) -> Result<RouteRegistry<CompiledRoute>> {
    let explicit_routes = collect_explicit_routes(base);
    let mut global_list_opt: Option<Vec<(Arc<dyn GatewayPlugin>, i32)>> = None;

    let build_compiled = |route: &Arc<galax_router::Route>| -> Result<CompiledRoute> {
        let plugins = if global_plugins_unchanged
            && let Some(prev_reg) = prev
            && let Some(old_entry) = prev_reg.entries().get(&route.id)
            && old_entry.route.plugins == route.plugins
        {
            old_entry.data.plugins.clone()
        } else {
            let global_list = match global_list_opt {
                Some(ref list) => list,
                None => {
                    let built = resolve_global_plugin_list(&base.global_plugins, instance_cache)?;
                    global_list_opt = Some(built);
                    global_list_opt.as_ref().expect("已初始化 global_list_opt")
                }
            };
            let mut merged_list = global_list.clone();
            for (idx, def) in route.plugins.iter().enumerate() {
                let plugin = instance_cache
                    .get_or_create(&route.id, idx, def)
                    .with_context(|| {
                        format!("路由 [id={}] 插件 [name={}] 构建失败", route.id, def.name)
                    })?;
                merged_list.push((plugin, def.order));
            }
            merged_list.sort_by_key(|item| item.1);
            let ordered_plugins: Vec<Arc<dyn GatewayPlugin>> =
                merged_list.into_iter().map(|item| item.0).collect();
            Arc::new(galax_plugin::CompiledPluginPipeline::from_plugins(
                ordered_plugins,
            ))
        };

        let peer_policy = PrecomputedPeerPolicy::from_route(route, &base.services, global_timeouts);
        Ok(CompiledRoute {
            plugins,
            peer_policy,
            lb: resolve_compiled_lb(route, lb_registry),
            route_label: Arc::from(route.id.as_str()),
            direct_target: preparse_direct_target(route),
        })
    };

    if global_plugins_unchanged && let Some(prev_reg) = prev {
        let mut new_ids = HashSet::with_capacity(explicit_routes.len());
        let mut upserts = Vec::new();
        for def in explicit_routes {
            new_ids.insert(def.id.clone());
            let unchanged = prev_reg.entries().get(&def.id).is_some_and(|old| {
                let r = &old.route;
                r.uri == def.uri
                    && r.order == def.order
                    && r.predicates == def.predicates
                    && r.plugins == def.plugins
                    && r.strip_prefix == def.strip_prefix
                    && r.strip_index == def.strip_index
                    && r.timeout == def.timeout
            });
            if !unchanged {
                upserts.push(def);
            }
        }
        let removals: Vec<String> = prev_reg
            .entries()
            .keys()
            .filter(|id| !new_ids.contains(*id))
            .cloned()
            .collect();
        return prev_reg.apply_route_changes_with(upserts, &removals, build_compiled);
    }

    RouteRegistry::with_payload(explicit_routes, build_compiled)
}

/// 收集显式路由（base.routes + MCP 路由），不再混入自动发现兜底路由。
pub(crate) fn collect_explicit_routes(base: &DynamicConfig) -> Vec<RouteDefinition> {
    let mut merged = base.routes.to_vec();

    // 展开 MCP 路由:所有 mcp_services 共享一条 catch-all 路由。
    if !base.mcp_services.is_empty() {
        let mut paths = vec![format!("{}/**", base.mcp.path_prefix)];
        for svc in &base.mcp_services {
            if let Some(ref bp) = svc.base_path {
                let bp_trimmed = bp.trim_end_matches('/');
                if !bp_trimmed.is_empty() {
                    paths.push(format!("{}/**", bp_trimmed));
                }
            }
        }
        merged.push(RouteDefinition {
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
        });
    }

    merged
}

/// 构建自动发现兜底路由映射（`service_name -> Arc<RouteEntry<CompiledRoute>>`），与显式路由树分离，
/// 保证高频微服务上下线不会触发显式路由树与插件缓存重建。
pub(crate) fn build_dynamic_routes(
    base: &DynamicConfig,
    discovered: &HashSet<String>,
    global_plugin_chain: &PluginChain,
    global_timeouts: &GlobalTimeouts,
    lb_registry: &LoadBalancerRegistry,
) -> HashMap<String, Arc<RouteEntry<CompiledRoute>>> {
    let existing_uris: HashSet<&str> = base.routes.iter().map(|r| r.uri.as_str()).collect();
    let mut dynamic_routes = HashMap::with_capacity(discovered.len());

    for svc in discovered {
        let service_cfg = base.services.get(svc);
        let (protocol, tls) = service_cfg.map(|s| (s.protocol, s.tls)).unwrap_or_default();
        let target = UpstreamTarget::LoadBalance {
            service_name: svc.clone(),
            is_tls: tls,
            protocol,
        };
        let target_uri = format!("{}{}", target.to_uri_prefix(), svc);
        if existing_uris.contains(target_uri.as_str()) {
            continue;
        }
        let def = RouteDefinition {
            id: format!("dynamic-{}-route", svc),
            uri: target_uri,
            order: i32::MAX,
            predicates: Predicates {
                path: Some(vec![format!("/{}/**", svc)]),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: Some(1),
            strip_index: None,
            timeout: None,
        };
        let route = Arc::new(galax_router::Route::from(def));
        let peer_policy =
            PrecomputedPeerPolicy::from_route(&route, &base.services, global_timeouts);
        let route_label = Arc::from(route.id.as_str());
        let lb = lb_registry.get_ready(svc);
        dynamic_routes.insert(
            svc.clone(),
            Arc::new(RouteEntry {
                route: route.clone(),
                data: CompiledRoute {
                    plugins: global_plugin_chain.clone(),
                    peer_policy,
                    lb,
                    route_label,
                    direct_target: preparse_direct_target(&route),
                },
            }),
        );
    }
    dynamic_routes
}

/// 构建仅含全局插件的预编译流水线，供自动发现兜底路由共享。
pub(crate) fn build_global_plugin_chain(
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
) -> Result<PluginChain> {
    let mut list = Vec::with_capacity(global_plugins.len());
    for (idx, def) in global_plugins.iter().enumerate() {
        let plugin = instance_cache
            .get_or_create("global", idx, def)
            .with_context(|| format!("全局插件 [name={}] 构建失败", def.name))?;
        list.push((plugin, def.order));
    }
    list.sort_by_key(|item| item.1);
    let ordered: Vec<Arc<dyn GatewayPlugin>> = list.into_iter().map(|item| item.0).collect();
    Ok(Arc::new(
        galax_plugin::CompiledPluginPipeline::from_plugins(ordered),
    ))
}

/// 构建 MCP 自定义路径表:base_path 及其派生端点路径(`/sse`、`/messages`)
/// 构建期一次算好,请求匹配零分配。与 `build_mcp_registry` 一致仅收录
/// enabled 服务,且仅收录 base_path 非空的服务——无自定义路径的服务走
/// 默认前缀匹配降级,无需进表。
fn build_mcp_custom_paths(services: &[McpServiceConfig]) -> Vec<galax_mcp::McpCustomPath> {
    services
        .iter()
        .filter(|s| s.enabled)
        .filter_map(|s| {
            let bp = s.base_path.as_deref()?.trim_end_matches('/');
            if bp.is_empty() {
                return None;
            }
            Some(galax_mcp::McpCustomPath {
                id: s.id.clone(),
                base_path: bp.to_string(),
                sse_path: format!("{bp}/sse"),
                messages_path: format!("{bp}/messages"),
            })
        })
        .collect()
}

/// 基于给定的 base 配置与 discovered 服务名集合,合并重建 [`GatewayState`]。
///
/// `prefetched` 为锁外预取的远程 OpenAPI 解析结果(见 [`super::mcp::prefetch_mcp_openapi`]),
/// 持锁构建期间不再发起网络请求。
pub(crate) fn try_build_state(
    base: &DynamicConfig,
    discovered: &HashSet<String>,
    default_cert_paths: Option<(&str, &str)>,
    prefetched: &PrefetchedOpenapi,
    instance_cache: &PluginInstanceCache,
    global_timeouts: &GlobalTimeouts,
    lb_registry: &LoadBalancerRegistry,
) -> Result<(GatewayState, usize)> {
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
            mcp_registry: Arc::new(build_mcp_registry(&base.mcp_services, prefetched)?),
            // 端点匹配用的自定义路径表随 state 一次算好,派生端点路径
            // 预计算,请求匹配零分配(见 build_mcp_custom_paths)
            mcp_custom_paths: Arc::new(build_mcp_custom_paths(&base.mcp_services)),
            mcp_path_prefix: base.mcp.path_prefix.clone(),
            mcp_sse_endpoint_mode: base.mcp.sse_endpoint_mode,
        },
        merged_count,
    ))
}

/// 选择性状态重建的配置与维度范围参数。
pub(crate) struct SelectiveRebuildParams<'a> {
    pub base: &'a DynamicConfig,
    pub discovered: &'a HashSet<String>,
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
        base,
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
    let mcp_registry = if need_mcp {
        Arc::new(build_mcp_registry(&base.mcp_services, prefetched)?)
    } else {
        prev.mcp_registry.clone()
    };
    // 自定义路径表与 mcp_registry 同维重建/复用:仅在 MCP 维度变更时重算,
    // 否则沿用旧快照,保证二者出自同一版本
    let (mcp_custom_paths, mcp_path_prefix, mcp_sse_endpoint_mode) = if need_mcp {
        (
            Arc::new(build_mcp_custom_paths(&base.mcp_services)),
            base.mcp.path_prefix.clone(),
            base.mcp.sse_endpoint_mode,
        )
    } else {
        (
            prev.mcp_custom_paths.clone(),
            prev.mcp_path_prefix.clone(),
            prev.mcp_sse_endpoint_mode,
        )
    };
    Ok(GatewayState {
        route_registry,
        dynamic_routes,
        global_plugin_chain,
        tls_cert_manager,
        mcp_registry,
        mcp_custom_paths,
        mcp_path_prefix,
        mcp_sse_endpoint_mode,
    })
}
