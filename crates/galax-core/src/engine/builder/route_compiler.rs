//! 路由表与兜底发现路由编译器：负责增量差异比对、插件流水线装配与直连目标预解析。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv6Addr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result};

use galax_model::{
    PluginDefinition, Predicates, RouteDefinition, RuntimeConfig, ServiceConfig, ServiceName,
    UpstreamTarget,
};
use galax_plugin::{CompiledPluginPipeline, GatewayPlugin};
use galax_router::{Route, RouteEntry, RouteRegistry};

use super::super::{CompiledDirectTarget, CompiledRoute, MCP_ROUTE_ID, RouteExecutor};
use super::plugin_cache::{
    PluginCacheStaged, PluginChain, PluginInstanceCache, resolve_global_plugin_list,
};
use super::policy_slots::PolicySlotTable;
use crate::proxy::proxy_err;

/// 路由编译上下文（收敛插件缓存、事务暂存区与可变槽位草稿，隔离锁外编译副作用）。
pub(crate) struct RouteBuildContext<'a> {
    pub instance_cache: &'a PluginInstanceCache,
    pub staged_plugins: &'a mut PluginCacheStaged,
    pub policy_slots: Option<&'a mut PolicySlotTable>,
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

/// 编译期预解析 `UpstreamTarget::Direct` 为强类型结构，消除热路径 IPv6/端口解析与 `format!`。
fn preparse_direct_target(route: &Route) -> Option<CompiledDirectTarget> {
    let UpstreamTarget::Direct { host, is_tls, .. } = &route.target else {
        return None;
    };
    let default_port: u16 = if *is_tls { 443 } else { 80 };
    if let Ok(addr) = host.parse::<SocketAddr>() {
        return Some(CompiledDirectTarget::SocketAddr(addr));
    }
    let parsed = if host.starts_with('[') {
        if let Some((inner, p)) = host.strip_prefix('[').and_then(|s| s.split_once(']')) {
            if inner.parse::<Ipv6Addr>().is_err() {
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
    } else if host.parse::<Ipv6Addr>().is_ok() {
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
struct RouteCompileState<'a> {
    base: &'a RuntimeConfig,
    prev: Option<&'a Arc<RouteRegistry<CompiledRoute>>>,
    global_plugins_unchanged: bool,
    instance_cache: &'a PluginInstanceCache,
    staged_plugins: &'a mut PluginCacheStaged,
    policy_slots: Option<&'a mut PolicySlotTable>,
    global_list_opt: Option<Vec<(Arc<dyn GatewayPlugin>, i32)>>,
    shared_global_chain_opt: Option<PluginChain>,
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
            .and_then(|prev_reg| prev_reg.entries().get(route.id.as_ref()))
            .map(|old| old.payload.metrics.clone())
            .unwrap_or_default();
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
        Ok(CompiledRoute {
            executor: RouteExecutor::for_target(&route.target),
            plugins,
            direct_target: preparse_direct_target(route),
            service_slot,
            timeout_slot,
            metrics,
        })
    }

    /// 复用旧路由流水线或与全局插件按优先级合并编译。
    fn resolve_route_plugins(&mut self, route: &Route) -> Result<PluginChain> {
        if self.global_plugins_unchanged
            && let Some(prev_reg) = self.prev
            && let Some(old_entry) = prev_reg.entries().get(route.id.as_ref())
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
        Ok(Arc::new(CompiledPluginPipeline::from_plugins(
            ordered_plugins,
        )))
    }
}

/// 抽取增量路由增删差异列表，避免全量比对逻辑与编译驱动杂糅。
fn collect_incremental_route_diff(
    base: &RuntimeConfig,
    mcp_route: Option<&RouteDefinition>,
    prev_reg: &RouteRegistry<CompiledRoute>,
) -> (Vec<RouteDefinition>, Vec<String>) {
    let total = base.routes.len() + usize::from(mcp_route.is_some());
    let mut new_ids = HashSet::with_capacity(total);
    let mut upserts = Vec::new();
    for def in base.routes.iter().chain(mcp_route) {
        new_ids.insert(def.id.as_str());
        let unchanged = prev_reg.entries().get(def.id.as_str()).is_some_and(|old| {
            let r = &old.route;
            r.uri.as_ref() == def.uri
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
    let removals = prev_reg
        .entries()
        .keys()
        .filter(|id| !new_ids.contains(id.as_ref()))
        .map(|id| id.to_string())
        .collect();
    (upserts, removals)
}

/// 构建编译期固化路由注册表 [`RouteRegistry<CompiledRoute>`]：
/// 在控制面构建阶段直接把每条路由的预分桶插件流水线、协议执行器与直连目标挂到路由节点；
/// 增量模式下仅克隆发生变更的路由条目，若无增删改则直接复用旧 `Arc<RouteRegistry<CompiledRoute>>`。
pub(crate) fn build_compiled_route_registry(
    base: &RuntimeConfig,
    build_ctx: &mut RouteBuildContext<'_>,
    prev: Option<&Arc<RouteRegistry<CompiledRoute>>>,
    global_plugins_unchanged: bool,
) -> Result<Arc<RouteRegistry<CompiledRoute>>> {
    let mcp_route = build_mcp_catchall_route(base);

    if global_plugins_unchanged && let Some(prev_reg) = prev {
        let (upserts, removals) =
            collect_incremental_route_diff(base, mcp_route.as_ref(), prev_reg);
        if upserts.is_empty() && removals.is_empty() {
            return Ok(Arc::clone(prev_reg));
        }
        if let Some(slots) = build_ctx.policy_slots.as_deref_mut() {
            for id in &removals {
                slots.clear_route_timeout(id);
            }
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
        };
        return prev_reg
            .apply_route_changes_with(upserts, &removals, |route| state.compile_route(route))
            .map(Arc::new)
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
    };
    RouteRegistry::with_payload_refs(base.routes.iter().chain(mcp_route.as_ref()), |route| {
        state.compile_route(route)
    })
    .map(Arc::new)
    .context("构建路由注册表失败")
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
    let existing_uris: HashSet<&str> = route_registry
        .entries()
        .values()
        .map(|entry| entry.route.uri.as_ref())
        .collect();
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
                    executor: RouteExecutor::Http,
                    plugins: global_plugin_chain.clone(),
                    direct_target: preparse_direct_target(&route),
                    service_slot,
                    timeout_slot: None,
                    metrics,
                },
            }),
        );
    }
    dynamic_routes
}
