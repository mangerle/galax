use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;

use galax_lb::LoadBalancerRegistry;
use galax_model::{LbPolicy, RuntimeConfig, ServiceConfig, ServiceName, UpstreamProtocol};
use galax_plugin::{GatewayPlugin, PluginBuildContext, create_plugin_with_context};
use galax_router::{
    PluginDefinition, Predicates, RouteDefinition, RouteEntry, RouteRegistry, UpstreamTarget,
};

use super::{
    CompiledDirectTarget, CompiledLbBinding, CompiledRoute, MCP_ROUTE_ID, RouteExecutor,
    ServiceRuntimePolicy,
};
use crate::proxy::proxy_err;
use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};

mod state;

pub(crate) use state::{
    FullBuildParams, SelectiveRebuildParams, rebuild_state_with_timeouts, try_build_state,
    try_rebuild_state_selective,
};

/// 锁外预取的远程 OpenAPI 解析结果:service_id -> 解析结果。
/// 构建函数持锁执行,期间不得发起网络请求(见 [`galax_mcp::openapi::prefetch_openapi`])。
/// 错误用 `String` 而非 `anyhow::Error`:预取结果需整体 Clone(发现变更高频
/// 触发时复用缓存),anyhow::Error 不可 Clone。
pub(crate) type PrefetchedOpenapi = galax_mcp::openapi::PrefetchedOpenapi;

/// 单条路由的插件执行流水线:按阶段预分桶固化的只读共享实例。
pub type PluginChain = Arc<galax_plugin::CompiledPluginPipeline>;

/// 插件实例缓存槽位标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct PluginInstanceKey {
    scope: String,
    ordinal: usize,
    name: String,
}

/// 单个插件缓存槽位。
///
/// 槽位只在控制面编译期访问；使用独立互斥锁串行化同一插件的配置派生与替换，
/// 不同插件槽位可并行编译，同时保证并发配置构建不会以旧配置覆盖新配置。
struct PluginInstanceSlot {
    args: Option<serde_json::Value>,
    plugin: Arc<dyn GatewayPlugin>,
}

type PluginSlotCell = Arc<Mutex<Option<PluginInstanceSlot>>>;
type PluginSlots = HashMap<PluginInstanceKey, PluginSlotCell>;

/// 实例级插件缓存：每个“作用域 + 序号 + 插件名”槽位最多保存一个实例。
///
/// 热更新时通过结构化键 O(1) 找到旧实例，并基于旧实例派生代际独立的新实例。
/// 旧代际继续持有旧 `Arc`，新代际只看到新配置，从架构上消除请求生命周期内的配置撕裂。
/// 缓存归属于单个 [`super::Gateway`] 实例，避免多网关并存时互相误清理。
#[derive(Clone, Default)]
pub(crate) struct PluginInstanceCache {
    inner: Arc<Mutex<PluginSlots>>,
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
        let slot = {
            let mut slots = self.inner.lock();
            slots
                .entry(key)
                .or_insert_with(|| Arc::new(Mutex::new(None)))
                .clone()
        };
        let mut slot = slot.lock();

        if let Some(existing) = slot.as_ref()
            && existing.args == def.args
        {
            return Ok(existing.plugin.clone());
        }

        let forked = match slot.as_ref() {
            Some(existing) => existing.plugin.fork_with_config(def.args.as_ref())?,
            None => None,
        };
        let plugin = match forked {
            Some(forked) => {
                forked.attach_build_context(&self.context);
                forked
            }
            None => create_plugin_with_context(def, &self.context)?,
        };
        *slot = Some(PluginInstanceSlot {
            args: def.args.clone(),
            plugin: plugin.clone(),
        });
        log::info!(
            "插件实例已派生新配置代际: scope={}, name={}, ordinal={}",
            scope,
            def.name,
            ordinal
        );
        Ok(plugin)
    }

    /// 清理未在活跃键集合中的孤儿插件实例。
    pub(crate) fn cleanup_orphans(&self, active_keys: &HashSet<PluginInstanceKey>) {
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

/// 生成结构化插件实例缓存键，防止同作用域同名多插件串台。
fn plugin_cache_key_at(scope: &str, ordinal: usize, def: &PluginDefinition) -> PluginInstanceKey {
    PluginInstanceKey {
        scope: scope.to_string(),
        ordinal,
        name: def.name.clone(),
    }
}

/// 收集当前配置中全局插件与路由插件的活跃缓存键集合。
pub(crate) fn collect_active_plugin_keys(
    global_plugins: &[PluginDefinition],
    route_registry: &RouteRegistry<CompiledRoute>,
) -> HashSet<PluginInstanceKey> {
    let route_plugin_count = route_registry
        .entries()
        .values()
        .map(|entry| entry.route.plugins.len())
        .sum::<usize>();
    let mut keys = HashSet::with_capacity(global_plugins.len().saturating_add(route_plugin_count));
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

/// 为所有已配置及已发现服务构建运行期策略表（LB 绑定 + 预计算超时策略）。
pub(crate) fn build_service_policies(
    services: &BTreeMap<String, ServiceConfig>,
    discovered: &HashSet<ServiceName>,
    lb_registry: &LoadBalancerRegistry,
    global_timeouts: &GlobalTimeouts,
) -> HashMap<String, ServiceRuntimePolicy> {
    let mut policies = HashMap::with_capacity(services.len() + discovered.len());
    for (name, cfg) in services {
        let timeout = cfg.timeout.as_ref();
        policies.insert(
            name.clone(),
            ServiceRuntimePolicy {
                lb: CompiledLbBinding {
                    lb: lb_registry.get_ready(name),
                    policy: cfg.lb_policy,
                },
                timeout: cfg.timeout.clone(),
                http_peer_policy: PrecomputedPeerPolicy::from_parts(
                    UpstreamProtocol::Http,
                    None,
                    timeout,
                    false,
                    global_timeouts,
                ),
                h2_peer_policy: PrecomputedPeerPolicy::from_parts(
                    UpstreamProtocol::Http2,
                    None,
                    timeout,
                    false,
                    global_timeouts,
                ),
                ws_peer_policy: PrecomputedPeerPolicy::from_parts(
                    UpstreamProtocol::WebSocket,
                    None,
                    timeout,
                    true,
                    global_timeouts,
                ),
            },
        );
    }
    for svc in discovered {
        if policies.contains_key(svc.as_str()) {
            continue;
        }
        if let Some(ready_lb) = lb_registry.get_ready(svc.as_str()) {
            policies.insert(
                svc.as_str().to_string(),
                ServiceRuntimePolicy {
                    lb: CompiledLbBinding {
                        lb: Some(ready_lb),
                        policy: LbPolicy::default(),
                    },
                    timeout: None,
                    http_peer_policy: PrecomputedPeerPolicy::from_parts(
                        UpstreamProtocol::Http,
                        None,
                        None,
                        false,
                        global_timeouts,
                    ),
                    h2_peer_policy: PrecomputedPeerPolicy::from_parts(
                        UpstreamProtocol::Http2,
                        None,
                        None,
                        false,
                        global_timeouts,
                    ),
                    ws_peer_policy: PrecomputedPeerPolicy::from_parts(
                        UpstreamProtocol::WebSocket,
                        None,
                        None,
                        true,
                        global_timeouts,
                    ),
                },
            );
        }
    }
    policies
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
    })
}

/// 构建编译期固化路由注册表 [`RouteRegistry<CompiledRoute>`]：
/// 在控制面构建阶段直接把每条路由的预分桶插件流水线、协议执行器与直连目标挂到路由节点；
/// 增量模式下仅克隆发生变更的路由条目，若无增删改则直接复用旧 `Arc<RouteRegistry<CompiledRoute>>`。
pub(crate) fn build_compiled_route_registry(
    base: &RuntimeConfig,
    instance_cache: &PluginInstanceCache,
    prev: Option<&Arc<RouteRegistry<CompiledRoute>>>,
    global_plugins_unchanged: bool,
) -> Result<Arc<RouteRegistry<CompiledRoute>>> {
    let mcp_route = build_mcp_catchall_route(base);
    let mut global_list_opt: Option<Vec<(Arc<dyn GatewayPlugin>, i32)>> = None;
    let mut shared_global_chain_opt: Option<PluginChain> = None;

    let build_compiled = |route: &Arc<galax_router::Route>| -> Result<
        CompiledRoute,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let plugins = if global_plugins_unchanged
            && let Some(prev_reg) = prev
            && let Some(old_entry) = prev_reg.entries().get(&route.id)
            && old_entry.route.plugins == route.plugins
        {
            old_entry.data.plugins.clone()
        } else if route.plugins.is_empty() {
            if let Some(ref chain) = shared_global_chain_opt {
                chain.clone()
            } else {
                let global_list = match global_list_opt {
                    Some(ref list) => list,
                    None => {
                        let built =
                            resolve_global_plugin_list(&base.global_plugins, instance_cache)?;
                        global_list_opt = Some(built);
                        global_list_opt.as_ref().expect("已初始化 global_list_opt")
                    }
                };
                let mut sorted = global_list.clone();
                sorted.sort_by_key(|item| item.1);
                let ordered: Vec<Arc<dyn GatewayPlugin>> =
                    sorted.into_iter().map(|item| item.0).collect();
                let chain = Arc::new(galax_plugin::CompiledPluginPipeline::from_plugins(ordered));
                shared_global_chain_opt = Some(chain.clone());
                chain
            }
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

        let metrics = prev
            .and_then(|prev_reg| prev_reg.entries().get(&route.id))
            .map(|old| old.data.metrics.clone())
            .unwrap_or_default();
        Ok(CompiledRoute {
            executor: RouteExecutor::for_target(&route.target),
            plugins,
            route_label: Arc::from(route.id.as_str()),
            direct_target: preparse_direct_target(route),
            metrics,
        })
    };

    if global_plugins_unchanged && let Some(prev_reg) = prev {
        let total = base.routes.len() + usize::from(mcp_route.is_some());
        let mut new_ids = HashSet::with_capacity(total);
        let mut upserts = Vec::new();
        for def in base.routes.iter().chain(mcp_route.as_ref()) {
            new_ids.insert(def.id.as_str());
            let unchanged = prev_reg.entries().get(def.id.as_str()).is_some_and(|old| {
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
                upserts.push(def.clone());
            }
        }
        let removals: Vec<String> = prev_reg
            .entries()
            .keys()
            .filter(|id| !new_ids.contains(id.as_str()))
            .cloned()
            .collect();
        if upserts.is_empty() && removals.is_empty() {
            return Ok(Arc::clone(prev_reg));
        }
        return prev_reg
            .apply_route_changes_with(upserts, &removals, build_compiled)
            .map(Arc::new)
            .context("增量重建路由注册表失败");
    }

    let explicit_routes: Vec<RouteDefinition> = base
        .routes
        .iter()
        .chain(mcp_route.as_ref())
        .cloned()
        .collect();
    RouteRegistry::with_payload(explicit_routes, build_compiled)
        .map(Arc::new)
        .context("构建路由注册表失败")
}

/// 构建自动发现兜底路由映射（`service_name -> Arc<RouteEntry<CompiledRoute>>`），与显式路由树分离，
/// 保证高频微服务上下线不会触发显式路由树与插件缓存重建；同名路由直接复用旧条目的
/// [`RouteMetricCache`](crate::metrics::RouteMetricCache) 避免指标槽位反复冷启动。
pub(crate) fn build_dynamic_routes(
    base: &RuntimeConfig,
    discovered: &HashSet<ServiceName>,
    global_plugin_chain: &PluginChain,
    prev_dynamic_routes: Option<&HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>>,
) -> HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>> {
    let existing_uris: HashSet<&str> = base.routes.iter().map(|r| r.uri.as_str()).collect();
    let mut dynamic_routes = HashMap::with_capacity(discovered.len());

    for svc in discovered {
        let service_cfg = base.services.get(svc.as_str());
        let (protocol, tls) = service_cfg.map(|s| (s.protocol, s.tls)).unwrap_or_default();
        let target = UpstreamTarget::LoadBalance {
            service_name: svc.as_str().to_string(),
            is_tls: tls,
            protocol,
        };
        let target_uri = format!("{}{}", target.to_uri_prefix(), svc.as_str());
        if existing_uris.contains(target_uri.as_str()) {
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
        };
        let route = Arc::new(galax_router::Route::from(def));
        let route_label = Arc::from(route.id.as_str());
        let metrics = prev_dynamic_routes
            .and_then(|prev| prev.get(svc))
            .map(|entry| entry.data.metrics.clone())
            .unwrap_or_default();
        dynamic_routes.insert(
            svc.clone(),
            Arc::new(RouteEntry {
                route: route.clone(),
                data: CompiledRoute {
                    executor: RouteExecutor::Http,
                    plugins: global_plugin_chain.clone(),
                    route_label,
                    direct_target: preparse_direct_target(&route),
                    metrics,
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
