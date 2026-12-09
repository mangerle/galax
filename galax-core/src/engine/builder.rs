use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;

use galax_common::{DynamicConfig, McpServiceConfig};
use galax_plugin::{GatewayPlugin, create_plugin};
use galax_router::{PluginDefinition, Predicates, RouteDefinition, RouteRegistry, UpstreamTarget};

use super::mcp::build_mcp_registry;
use super::{GatewayState, MCP_ROUTE_ID};

/// 锁外预取的远程 OpenAPI 解析结果:service_id -> 解析结果。
/// 构建函数持锁执行,期间不得发起网络请求(见 [`super::mcp::prefetch_mcp_openapi`])。
/// 错误用 `String` 而非 `anyhow::Error`:预取结果需整体 Clone(发现变更高频
/// 触发时复用缓存),anyhow::Error 不可 Clone。
pub(crate) type PrefetchedOpenapi =
    HashMap<String, Result<Vec<galax_mcp::openapi::ParsedToolPair>, String>>;

/// 单条路由的插件执行流水线:按阶段预分桶固化的只读共享实例。
pub type PluginChain = Arc<galax_plugin::CompiledPluginPipeline>;

/// 路由 id → 插件执行链 的缓存表。
pub type PluginCache = HashMap<String, PluginChain>;

/// 实例级插件缓存:按 (挂载范围, 插件名, args) 键复用插件实例。
///
/// 热更新(配置变更重建插件链)时,配置未变的插件复用旧实例,保留运行期状态
/// (限流桶余量、熔断器 Open/Closed 状态等);同时归属于单个 [`super::Gateway`] 实例,
/// 彻底避免多网关实例并存（如并行测试或嵌入多实例）时互相误清理活跃插件。
#[derive(Clone, Default)]
pub(crate) struct PluginInstanceCache {
    inner: Arc<Mutex<HashMap<String, Arc<dyn GatewayPlugin>>>>,
}

impl PluginInstanceCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get_or_create(
        &self,
        scope: &str,
        def: &PluginDefinition,
    ) -> Result<Arc<dyn GatewayPlugin>> {
        let key = plugin_cache_key(scope, def);
        let scope_name_prefix = format!("{scope}:{}:", def.name);
        {
            let mut guard = self.inner.lock();
            if let Some(existing) = guard.get(&key) {
                return Ok(existing.clone());
            }
            // 若同作用域同名插件的旧实例支持原位热更新，直接更新参数并迁移缓存键，
            // 保留并发计数、熔断窗口等活跃运行态。
            if let Some(old_key) = guard
                .keys()
                .find(|k| k.starts_with(&scope_name_prefix))
                .cloned()
                && let Some(existing) = guard.get(&old_key).cloned()
                && existing.try_reconfigure(def.args.as_ref())?
            {
                guard.remove(&old_key);
                guard.insert(key, existing.clone());
                log::info!(
                    "插件实例已原位热更新配置并保留运行态: scope={}, name={}",
                    scope,
                    def.name
                );
                return Ok(existing);
            }
        }
        // create_plugin 在锁外执行(可能较重),随后双检插入,并发构建时先创建者胜
        let plugin = create_plugin(def)?;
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

/// 生成插件实例缓存的唯一标识键 (scope:name:args)
pub fn plugin_cache_key(scope: &str, def: &PluginDefinition) -> String {
    format!(
        "{scope}:{}:{}",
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
    route_registry: &RouteRegistry,
) -> HashSet<String> {
    let mut keys = HashSet::new();
    for def in global_plugins {
        keys.insert(plugin_cache_key("global", def));
    }
    for (route_id, entry) in route_registry.entries() {
        for def in &entry.route.plugins {
            keys.insert(plugin_cache_key(route_id, def));
        }
    }
    keys
}

/// 针对给定的路由表和全局插件列表,使用指定的实例缓存构建插件链缓存,并执行优先级预合并排序。
///
/// fail-closed 语义:任一插件构建失败(未知插件名/配置解析失败)即整体返回错误,
/// 由调用方保留旧 state 并计入重建失败指标。
/// 针对给定路由表构建插件流水线缓存：若全局插件与单条路由的插件定义均未变化，
/// 直接复用旧 `GatewayState` 中已编译分桶的 `Arc<CompiledPluginPipeline>`，避免全量重排与重分桶。
pub(crate) fn build_plugin_cache_incremental(
    route_registry: &RouteRegistry,
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
    prev: Option<(&RouteRegistry, &PluginCache)>,
    global_plugins_unchanged: bool,
) -> Result<PluginCache> {
    if global_plugins_unchanged && let Some((prev_registry, prev_cache)) = prev {
        let mut plugin_map = HashMap::with_capacity(route_registry.route_count());
        let mut global_list_opt: Option<Vec<(Arc<dyn GatewayPlugin>, i32)>> = None;

        for (route_id, entry) in route_registry.entries() {
            let route = &entry.route;
            if let Some(old_entry) = prev_registry.entries().get(route_id)
                && old_entry.route.plugins == route.plugins
                && let Some(existing_chain) = prev_cache.get(route_id)
            {
                plugin_map.insert(route_id.clone(), existing_chain.clone());
                continue;
            }

            let global_list = match global_list_opt {
                Some(ref list) => list,
                None => {
                    let mut list = Vec::with_capacity(global_plugins.len());
                    for def in global_plugins {
                        let plugin = instance_cache
                            .get_or_create("global", def)
                            .with_context(|| format!("全局插件 [name={}] 构建失败", def.name))?;
                        list.push((plugin, def.order));
                    }
                    global_list_opt = Some(list);
                    global_list_opt.as_ref().expect("已初始化 global_list_opt")
                }
            };

            let mut merged_list = global_list.clone();
            for def in &route.plugins {
                let plugin = instance_cache
                    .get_or_create(route_id, def)
                    .with_context(|| {
                        format!("路由 [id={}] 插件 [name={}] 构建失败", route.id, def.name)
                    })?;
                merged_list.push((plugin, def.order));
            }
            merged_list.sort_by_key(|item| item.1);
            let ordered_plugins: Vec<Arc<dyn GatewayPlugin>> =
                merged_list.into_iter().map(|item| item.0).collect();
            plugin_map.insert(
                route_id.clone(),
                Arc::new(galax_plugin::CompiledPluginPipeline::from_plugins(
                    ordered_plugins,
                )),
            );
        }
        return Ok(plugin_map);
    }

    build_plugin_cache_with_cache(route_registry, global_plugins, instance_cache)
}

pub(crate) fn build_plugin_cache_with_cache(
    route_registry: &RouteRegistry,
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
) -> Result<PluginCache> {
    // 1. 预先解析全局插件及其优先级
    let mut global_list = Vec::new();
    for def in global_plugins {
        let plugin = instance_cache
            .get_or_create("global", def)
            .with_context(|| format!("全局插件 [name={}] 构建失败", def.name))?;
        global_list.push((plugin, def.order));
    }

    let mut plugin_map = HashMap::new();

    // 2. 遍历路由并进行混合稳定排序
    for (route_id, entry) in route_registry.entries() {
        let route = &entry.route;
        let mut merged_list = global_list.clone(); // 拷贝 Arc 指针和对应的 order

        for def in &route.plugins {
            let plugin = instance_cache
                .get_or_create(route_id, def)
                .with_context(|| {
                    format!("路由 [id={}] 插件 [name={}] 构建失败", route.id, def.name)
                })?;
            merged_list.push((plugin, def.order));
        }

        // 按照 order 优先级从小到大稳定排序,order 越小越先执行
        merged_list.sort_by_key(|item| item.1);

        let ordered_plugins: Vec<Arc<dyn GatewayPlugin>> =
            merged_list.into_iter().map(|item| item.0).collect();
        let route_chain: PluginChain = Arc::new(
            galax_plugin::CompiledPluginPipeline::from_plugins(ordered_plugins),
        );
        plugin_map.insert(route_id.clone(), route_chain);
    }
    Ok(plugin_map)
}

/// 针对给定的路由表和全局插件列表,构建独立插件缓存(不复用外部实例缓存),
/// 供无需跨热更新保留运行态的调用方使用。
pub fn build_plugin_cache(
    route_registry: &RouteRegistry,
    global_plugins: &[PluginDefinition],
) -> Result<PluginCache> {
    build_plugin_cache_with_cache(route_registry, global_plugins, &PluginInstanceCache::new())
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

/// 构建自动发现兜底路由映射（`service_name -> Arc<Route>`），与显式路由树分离，
/// 保证高频微服务上下线不会触发显式路由树与插件缓存重建。
pub(crate) fn build_dynamic_routes(
    base: &DynamicConfig,
    discovered: &HashSet<String>,
) -> HashMap<String, Arc<galax_router::Route>> {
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
        dynamic_routes.insert(svc.clone(), Arc::new(galax_router::Route::from(def)));
    }
    dynamic_routes
}

/// 构建仅含全局插件的预编译流水线，供自动发现兜底路由共享。
pub(crate) fn build_global_plugin_chain(
    global_plugins: &[PluginDefinition],
    instance_cache: &PluginInstanceCache,
) -> Result<PluginChain> {
    let mut list = Vec::with_capacity(global_plugins.len());
    for def in global_plugins {
        let plugin = instance_cache
            .get_or_create("global", def)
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
) -> Result<(GatewayState, usize)> {
    let registry = build_explicit_route_registry(base)?;
    let dynamic_routes = build_dynamic_routes(base, discovered);
    let merged_count = registry.route_count() + dynamic_routes.len();
    let cache = build_plugin_cache_with_cache(&registry, &base.global_plugins, instance_cache)?;
    let global_plugin_chain = build_global_plugin_chain(&base.global_plugins, instance_cache)?;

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
            plugin_cache: Arc::new(cache),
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

/// 构建显式 [`RouteRegistry`]（仅包含 `base.routes` 与 MCP 路由）。
pub(crate) fn build_explicit_route_registry(base: &DynamicConfig) -> Result<RouteRegistry> {
    let explicit_routes = collect_explicit_routes(base);
    RouteRegistry::new(explicit_routes)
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
}

/// 按 [`ChangeMask`](galax_common::ChangeMask) 细粒度选择性重建 state。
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
    } = params;
    let (route_registry, plugin_cache, dynamic_routes, global_plugin_chain) = if need_route {
        let registry = Arc::new(build_explicit_route_registry(base)?);
        let cache = Arc::new(build_plugin_cache_incremental(
            &registry,
            &base.global_plugins,
            instance_cache,
            Some((&prev.route_registry, &prev.plugin_cache)),
            global_plugins_unchanged,
        )?);
        let dyn_routes = Arc::new(build_dynamic_routes(base, discovered));
        let global_chain = if global_plugins_unchanged {
            prev.global_plugin_chain.clone()
        } else {
            build_global_plugin_chain(&base.global_plugins, instance_cache)?
        };
        (registry, cache, dyn_routes, global_chain)
    } else {
        (
            prev.route_registry.clone(),
            prev.plugin_cache.clone(),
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
        plugin_cache,
        tls_cert_manager,
        mcp_registry,
        mcp_custom_paths,
        mcp_path_prefix,
        mcp_sse_endpoint_mode,
    })
}
