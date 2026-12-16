use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;

use galax_lb::LoadBalancerRegistry;
use galax_model::{
    PluginDefinition, Predicates, RouteDefinition, RuntimeConfig, ServiceConfig, ServiceName,
    TimeoutConfig, UpstreamTarget,
};
use galax_plugin::{GatewayPlugin, PluginBuildContext, create_plugin_with_context};
use galax_router::{RouteEntry, RouteRegistry};

use super::{
    CompiledDirectTarget, CompiledLbBinding, CompiledRoute, MCP_ROUTE_ID, ProtocolPeerPolicies,
    RouteExecutor, ServiceRuntimePolicy,
};
use crate::proxy::proxy_err;
use crate::proxy::timeout::GlobalTimeouts;

mod state;

pub(crate) use state::{
    CompiledGeneration, FullBuildParams, SelectiveRebuildParams, rebuild_state_with_timeouts,
    try_build_state, try_rebuild_state_selective,
};

/// 路由超时槽位表触发紧凑重排的最小总槽位数阈值。
const COMPACT_MIN_SLOTS: usize = 1024;

/// 代际内不可变的紧凑策略槽位表（随 [`super::GatewayGeneration`] 原子发布）。
///
/// # 设计原理（Why）
/// 将服务策略与自定义路由超时从 `HashMap<String, _>` 改为按 `u32` 槽位索引的不可变切片，
/// 数据面 `CompiledRoute` 仅持有 8 字节槽位索引，彻底消灭请求路径上的哈希表计算与重复
/// `state.load()`；仅在服务/全局超时变更时 O(S + R_t) 重建紧凑切片，绝不重建百万级路由树。
///
/// 采用纯值语义 + `Arc` 快照替代跨代际共享 `Mutex`：锁外乐观编译在局部副本上完成槽位
/// 登记与清理，编译失败或并发回滚时直接丢弃局部副本，彻底消除状态污染；并在全量重建且
/// 空洞占比过高时支持槽位压缩（Compaction），防止长期运行内存单调膨胀。
#[derive(Clone, Default)]
pub(crate) struct PolicySlotTable {
    service_slots: ServiceSlotTable,
    route_timeout_slots: RouteTimeoutTable,
}

#[derive(Clone, Default)]
struct ServiceSlotTable {
    slots_by_name: HashMap<String, u32>,
    names_by_slot: Vec<String>,
}

#[derive(Clone)]
struct RouteTimeoutSpec {
    service_slot: Option<u32>,
    timeout: TimeoutConfig,
}

#[derive(Clone, Default)]
struct RouteTimeoutTable {
    slots_by_route_id: HashMap<Arc<str>, u32>,
    specs: Vec<Option<RouteTimeoutSpec>>,
}

impl PolicySlotTable {
    /// 为指定服务名分配或复用连续槽位下标。
    pub(crate) fn register_service(&mut self, name: &str) -> u32 {
        if let Some(&slot) = self.service_slots.slots_by_name.get(name) {
            return slot;
        }
        let slot = self.service_slots.names_by_slot.len() as u32;
        self.service_slots.names_by_slot.push(name.to_string());
        self.service_slots
            .slots_by_name
            .insert(name.to_string(), slot);
        slot
    }

    /// 无锁查询已有服务名的槽位下标（控制面与 MCP 无路由槽位回退专用）。
    pub(crate) fn service_slot(&self, name: &str) -> Option<u32> {
        self.service_slots.slots_by_name.get(name).copied()
    }

    /// 返回当前已登记服务槽位总数。
    pub(crate) fn service_count(&self) -> usize {
        self.service_slots.names_by_slot.len()
    }

    /// 为携带 `route.timeout` 的路由注册或更新预合并超时槽位。
    pub(crate) fn register_route_timeout(
        &mut self,
        route_id: &Arc<str>,
        service_slot: Option<u32>,
        timeout: &TimeoutConfig,
    ) -> u32 {
        let spec = RouteTimeoutSpec {
            service_slot,
            timeout: timeout.clone(),
        };
        if let Some(&slot) = self.route_timeout_slots.slots_by_route_id.get(route_id) {
            if let Some(entry) = self.route_timeout_slots.specs.get_mut(slot as usize) {
                *entry = Some(spec);
            }
            return slot;
        }
        let slot = self.route_timeout_slots.specs.len() as u32;
        self.route_timeout_slots.specs.push(Some(spec));
        self.route_timeout_slots
            .slots_by_route_id
            .insert(Arc::clone(route_id), slot);
        slot
    }

    /// 当路由删除或清空 `route.timeout` 时置空对应超时槽位。
    pub(crate) fn clear_route_timeout(&mut self, route_id: &str) {
        if let Some(&slot) = self.route_timeout_slots.slots_by_route_id.get(route_id)
            && let Some(entry) = self.route_timeout_slots.specs.get_mut(slot as usize)
        {
            *entry = None;
        }
    }

    /// 返回当前已分配路由超时槽位总数。
    pub(crate) fn route_timeout_count(&self) -> usize {
        self.route_timeout_slots.specs.len()
    }

    /// 判断超时槽位空洞是否超过压缩阈值（总槽位 > 1024 且空洞占比 > 50%）。
    pub(crate) fn should_compact(&self) -> bool {
        let total = self.route_timeout_slots.specs.len();
        if total <= COMPACT_MIN_SLOTS {
            return false;
        }
        let empty = self
            .route_timeout_slots
            .specs
            .iter()
            .filter(|spec| spec.is_none())
            .count();
        empty.saturating_mul(2) > total
    }

    /// 确保配置服务与发现服务均已登记槽位，并构建与槽位号严格对齐的密集 [`ServiceRuntimePolicy`] 切片。
    pub(crate) fn ensure_and_build_service_policies(
        &mut self,
        services: &BTreeMap<String, ServiceConfig>,
        discovered: &HashSet<ServiceName>,
        lb_registry: &LoadBalancerRegistry,
        global_timeouts: &GlobalTimeouts,
    ) -> Arc<[ServiceRuntimePolicy]> {
        for name in services.keys() {
            if !self.service_slots.slots_by_name.contains_key(name.as_str()) {
                let slot = self.service_slots.names_by_slot.len() as u32;
                self.service_slots.names_by_slot.push(name.clone());
                self.service_slots.slots_by_name.insert(name.clone(), slot);
            }
        }
        for svc in discovered {
            if !self.service_slots.slots_by_name.contains_key(svc.as_str()) {
                let slot = self.service_slots.names_by_slot.len() as u32;
                let s = svc.as_str().to_string();
                self.service_slots.names_by_slot.push(s.clone());
                self.service_slots.slots_by_name.insert(s, slot);
            }
        }
        self.build_service_policies_readonly(services, lb_registry, global_timeouts)
    }

    /// 只读构建与当前已登记槽位对齐的 [`ServiceRuntimePolicy`] 切片（不新增槽位）。
    pub(crate) fn build_service_policies_readonly(
        &self,
        services: &BTreeMap<String, ServiceConfig>,
        lb_registry: &LoadBalancerRegistry,
        global_timeouts: &GlobalTimeouts,
    ) -> Arc<[ServiceRuntimePolicy]> {
        let names = &self.service_slots.names_by_slot;
        let mut policies = Vec::with_capacity(names.len());
        for name in names {
            let cfg = services.get(name.as_str());
            let timeout = cfg.and_then(|c| c.timeout.as_ref());
            let policy = cfg.map(|c| c.lb_policy).unwrap_or_default();
            policies.push(ServiceRuntimePolicy {
                lb: CompiledLbBinding {
                    lb: lb_registry.get_ready(name),
                    policy,
                },
                timeout: timeout.cloned(),
                peer_policies: ProtocolPeerPolicies::from_timeouts(None, timeout, global_timeouts),
            });
        }
        policies.into()
    }

    /// 预合并所有自定义 `route.timeout` 槽位的三协议 Peer 策略（零路径重编热更新支撑）。
    pub(crate) fn build_route_timeout_policies(
        &self,
        service_policies: &[ServiceRuntimePolicy],
        global_timeouts: &GlobalTimeouts,
    ) -> Arc<[ProtocolPeerPolicies]> {
        let specs = &self.route_timeout_slots.specs;
        if specs.is_empty() {
            return Arc::from([]);
        }
        let fallback = ProtocolPeerPolicies::from_global(global_timeouts);
        let mut out = Vec::with_capacity(specs.len());
        for spec_opt in specs {
            match spec_opt {
                Some(spec) => {
                    let svc_timeout = spec
                        .service_slot
                        .and_then(|s| service_policies.get(s as usize))
                        .and_then(|p| p.timeout.as_ref());
                    out.push(ProtocolPeerPolicies::from_timeouts(
                        Some(&spec.timeout),
                        svc_timeout,
                        global_timeouts,
                    ));
                }
                None => out.push(fallback.clone()),
            }
        }
        out.into()
    }
}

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
#[derive(Clone)]
struct PluginInstanceSlot {
    args: Option<serde_json::Value>,
    plugin: Arc<dyn GatewayPlugin>,
}

type PluginSlots = HashMap<PluginInstanceKey, PluginInstanceSlot>;

/// 锁外编译期插件派生暂存集（仅在原子提交成功时合入共享 [`PluginInstanceCache`]）。
#[derive(Default)]
pub(crate) struct PluginCacheStaged {
    entries: HashMap<PluginInstanceKey, PluginInstanceSlot>,
}

impl PluginCacheStaged {
    /// 返回本次编译暂存的新建/派生插件槽位数量。
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 实例级插件缓存：每个“作用域 + 序号 + 插件名”槽位最多保存一个实例。
///
/// # 设计原理（Why）
/// 热更新编译在控制面 `state_mutex` 锁外执行，通过 [`resolve_staged`](Self::resolve_staged)
/// 仅对共享缓存执行只读查找并将新派生实例写入局部 [`PluginCacheStaged`]；待 `state_mutex`
/// 下版本号与基准快照校验通过后，再调用 [`commit_staged`](Self::commit_staged) 一次性提交。
/// 编译失败或并发冲突回滚时直接丢弃暂存集，彻底消除锁外编译污染共享缓存的风险。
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

    /// 锁外只读解析或派生插件实例，新实例仅写入调用方局部 `staged`，绝不原地修改共享缓存。
    pub(crate) fn resolve_staged(
        &self,
        staged: &mut PluginCacheStaged,
        scope: &str,
        ordinal: usize,
        def: &PluginDefinition,
    ) -> Result<Arc<dyn GatewayPlugin>> {
        let key = plugin_cache_key_at(scope, ordinal, def);
        if let Some(existing) = staged.entries.get(&key)
            && existing.args == def.args
        {
            return Ok(existing.plugin.clone());
        }

        let committed = self.inner.lock().get(&key).cloned();
        if let Some(existing) = committed.as_ref()
            && existing.args == def.args
        {
            return Ok(existing.plugin.clone());
        }

        let forked = match committed.as_ref() {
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
        staged.entries.insert(
            key,
            PluginInstanceSlot {
                args: def.args.clone(),
                plugin: plugin.clone(),
            },
        );
        log::info!(
            "插件实例已派生新配置代际: scope={}, name={}, ordinal={}",
            scope,
            def.name,
            ordinal
        );
        Ok(plugin)
    }

    /// 在持有控制面 `state_mutex` 的原子提交阶段，将编译期暂存的插件实例合入共享缓存。
    pub(crate) fn commit_staged(&self, staged: PluginCacheStaged) {
        if staged.is_empty() {
            return;
        }
        let mut guard = self.inner.lock();
        guard.extend(staged.entries);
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
    staged_plugins: &mut PluginCacheStaged,
) -> Result<Vec<(Arc<dyn GatewayPlugin>, i32)>> {
    let mut list = Vec::with_capacity(global_plugins.len());
    for (idx, def) in global_plugins.iter().enumerate() {
        let plugin = instance_cache
            .resolve_staged(staged_plugins, "global", idx, def)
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
        route: &Arc<galax_router::Route>,
    ) -> std::result::Result<CompiledRoute, Box<dyn std::error::Error + Send + Sync>> {
        let plugins = if self.global_plugins_unchanged
            && let Some(prev_reg) = self.prev
            && let Some(old_entry) = prev_reg.entries().get(route.id.as_ref())
            && old_entry.route.plugins == route.plugins
        {
            old_entry.payload.plugins.clone()
        } else if route.plugins.is_empty() {
            if let Some(ref chain) = self.shared_global_chain_opt {
                chain.clone()
            } else {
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
                let chain = Arc::new(galax_plugin::CompiledPluginPipeline::from_plugins(ordered));
                self.shared_global_chain_opt = Some(chain.clone());
                chain
            }
        } else {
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
            Arc::new(galax_plugin::CompiledPluginPipeline::from_plugins(
                ordered_plugins,
            ))
        };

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
        let total = base.routes.len() + usize::from(mcp_route.is_some());
        let mut new_ids = HashSet::with_capacity(total);
        let mut upserts = Vec::new();
        for def in base.routes.iter().chain(mcp_route.as_ref()) {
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
        let removals: Vec<String> = prev_reg
            .entries()
            .keys()
            .filter(|id| !new_ids.contains(id.as_ref()))
            .map(|id| id.to_string())
            .collect();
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
        let route = Arc::new(galax_router::Route::from(def));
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

/// 构建仅含全局插件的预编译流水线，供自动发现兜底路由共享。
pub(crate) fn build_global_plugin_chain(
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
    staged_plugins: &mut PluginCacheStaged,
) -> Result<PluginChain> {
    let mut list = resolve_global_plugin_list(global_plugins, instance_cache, staged_plugins)?;
    list.sort_by_key(|item| item.1);
    let ordered: Vec<Arc<dyn GatewayPlugin>> = list.into_iter().map(|item| item.0).collect();
    Ok(Arc::new(
        galax_plugin::CompiledPluginPipeline::from_plugins(ordered),
    ))
}
