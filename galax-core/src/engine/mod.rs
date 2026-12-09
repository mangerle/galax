use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use parking_lot::RwLock;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use galax_common::{DiscoveryConfig, DynamicConfig, TimeoutConfig};
use galax_config::{ChangeMask, ConfigStore};
use galax_discovery::{CompositeDiscoveryClient, DiscoveryClient};
use galax_lb::{LoadBalancerRegistry, ServiceLoadBalancer};
use galax_router::{RouteEntry, RouteRegistry};

use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};

mod builder;
mod coordinator;
mod mcp;

#[cfg(test)]
mod tests;

pub use builder::{PluginChain, collect_active_plugin_keys};
pub use mcp::run_mcp_refresh_loop;

/// 编译期预解析的直连目标，消除热路径 IPv6/端口解析与 `format!("{domain}:{port}")` 分配。
#[derive(Clone)]
pub enum CompiledDirectTarget {
    SocketAddr(std::net::SocketAddr),
    Domain {
        domain: Arc<str>,
        port: u16,
        cache_key: Arc<str>,
    },
    Invalid(&'static str),
}

/// 编译期固化的路由运行期执行快照：聚合预分桶插件流水线、预计算 Peer 策略、
/// 可选预绑定负载均衡器句柄、预解析直连目标与路由指标标签。
#[derive(Clone)]
pub struct CompiledRoute {
    pub plugins: PluginChain,
    pub peer_policy: PrecomputedPeerPolicy,
    pub lb: Option<Arc<ServiceLoadBalancer>>,
    pub route_label: Arc<str>,
    pub direct_target: Option<CompiledDirectTarget>,
}

/// 轻量化数据面代理引擎，实现 Pingora 的 [`pingora::proxy::ProxyHttp`] trait。
///
/// # 设计原理（Why）
/// 仅持有请求热路径所需的只读/并发安全句柄，不携带任何控制面状态、配置锁或缓存表，
/// 使 Pingora 工作线程克隆并持有的数据面对象保持极简与职责单一。
#[derive(Clone)]
pub struct ProxyEngine {
    pub state: Arc<ArcSwap<GatewayState>>,
    pub lb_registry: Arc<LoadBalancerRegistry>,
    pub session_registry: Arc<galax_mcp::SessionRegistry>,
    pub(crate) base_config: Arc<ArcSwap<DynamicConfig>>,
    pub(crate) global_timeouts: Arc<ArcSwap<GlobalTimeouts>>,
    pub(crate) dns_cache: mini_moka::sync::Cache<Arc<str>, crate::proxy::peer::DnsCacheEntry>,
    /// Direct DNS 解析 SingleFlight 在途表，防止缓存过期瞬间并发击穿系统 resolver
    pub(crate) dns_inflight: Arc<DashMap<Arc<str>, Arc<Notify>>>,
    pub(crate) shutdown: CancellationToken,
    /// 网关是否已完成至少一次有效配置提交；未就绪时数据面统一返回 503。
    pub(crate) ready: Arc<AtomicBool>,
}

impl ProxyEngine {
    /// 获取网关根停机取消令牌的克隆句柄。
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

pub(crate) use builder::{
    PluginInstanceCache, PrefetchedOpenapi, SelectiveRebuildParams, build_dynamic_routes,
    try_build_state, try_rebuild_state_selective,
};
pub(crate) use mcp::prefetch_mcp_openapi;

/// MCP 路由的统一 id:所有 mcp_services 共享一条 catch-all 路由。
pub(crate) const MCP_ROUTE_ID: &str = "__mcp_servers__";

/// 网关运行期核心状态，保证路由树与插件执行链更新的绝对原子一致性
#[derive(Clone)]
pub struct GatewayState {
    pub route_registry: Arc<RouteRegistry<CompiledRoute>>,
    /// 自动发现衍生的兜底路由（service_name -> 编译期路由条目），与显式路由树分离，服务上下线不触发主路由树重建
    pub dynamic_routes: Arc<HashMap<String, Arc<RouteEntry<CompiledRoute>>>>,
    /// 仅含全局插件的预编译流水线，供自动发现兜底路由共享
    pub global_plugin_chain: PluginChain,
    pub tls_cert_manager: Arc<crate::tls::TlsCertificateManager>,
    pub mcp_registry: Arc<galax_mcp::McpRegistry>,
    /// 预计算的 MCP 自定义路径表(含 base_path 派生端点路径)，供端点匹配复用：
    /// 构建期一次算好，请求匹配零分配，避免每请求克隆全部 MCP 服务并
    /// format! 拼接派生路径。热更新时仅 `need_mcp` 重建，否则与
    /// `mcp_registry` 一并复用旧快照，保证 custom_paths 与 mcp_registry
    /// 永远取自同一状态快照。
    pub mcp_custom_paths: Arc<Vec<galax_mcp::McpCustomPath>>,
    /// MCP 服务统一前缀(与 mcp_registry 同快照原子更新,避免与 base_config 撕裂)
    pub mcp_path_prefix: String,
    /// MCP SSE endpoint 事件格式(与 mcp_registry 同快照原子更新)
    pub mcp_sse_endpoint_mode: galax_common::SseEndpointMode,
}

/// 控制面协调状态（仅由后台控制面与控制台使用，彻底隔离于数据面热路径）。
pub struct ControlPlane {
    pub(super) discovered_services: Arc<ArcSwap<HashSet<String>>>,
    pub(super) last_synced_discovery: Arc<parking_lot::Mutex<Option<Vec<DiscoveryConfig>>>>,
    /// 控制面唯一写通道：所有配置、超时、发现集合与路由快照变更均由此锁串行化。
    pub(crate) state_mutex: Arc<tokio::sync::Mutex<()>>,
    /// 发现源对账独立串行锁：避免旧批次在锁外删除新批次刚加入的源。
    pub(super) discovery_write_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) rebuild_fail_count: Arc<AtomicU64>,
    pub config_store: Arc<RwLock<Option<Arc<dyn ConfigStore>>>>,
    pub config_store_notify: Arc<tokio::sync::Notify>,
    pub(super) default_cert_paths: Option<(String, String)>,
    pub(crate) plugin_instance_cache: PluginInstanceCache,
    /// 热更新失败时累积待重试的脏维度掩码，防止 Store 基线推进导致永久状态漂移。
    pub(super) pending_dirty_mask: Arc<parking_lot::Mutex<ChangeMask>>,
    /// 复合服务发现客户端（控制面持有所有权，统一负责多源同步与优雅停机销毁）
    pub discovery: Arc<CompositeDiscoveryClient>,
}

/// 网关运行时：由只读数据面 [`ProxyEngine`] 与控制面 [`ControlPlane`] 组合而成。
#[derive(Clone)]
pub struct Gateway {
    /// 轻量化数据面代理引擎
    pub engine: ProxyEngine,
    /// 控制面协调状态
    pub control: Arc<ControlPlane>,
}

impl std::ops::Deref for Gateway {
    type Target = ProxyEngine;

    fn deref(&self) -> &Self::Target {
        &self.engine
    }
}

impl Gateway {
    /// 创建一个新的网关实例。
    pub fn new(
        lb_registry: Arc<LoadBalancerRegistry>,
        initial_config: DynamicConfig,
        timeout_config: TimeoutConfig,
        default_cert_paths: Option<(String, String)>,
    ) -> Result<Self> {
        let global_timeouts_val = GlobalTimeouts::from_config(&timeout_config);

        let default_paths = default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()));
        let plugin_instance_cache = PluginInstanceCache::new();
        let (state, route_count) = try_build_state(
            &initial_config,
            &HashSet::new(),
            default_paths,
            &PrefetchedOpenapi::new(),
            &plugin_instance_cache,
            &global_timeouts_val,
            &lb_registry,
        )?;
        let global_timeouts = Arc::new(ArcSwap::from_pointee(global_timeouts_val));

        crate::metrics::ROUTES_COUNT.set(route_count as i64);

        let dns_cache = mini_moka::sync::Cache::builder()
            .max_capacity(1024)
            .time_to_live(Duration::from_secs(30))
            .build();

        let discovery = Arc::new(CompositeDiscoveryClient::new(vec![]));
        if lb_registry.discovery_client().is_none() {
            lb_registry.set_discovery_client(discovery.clone() as Arc<dyn DiscoveryClient>);
        }

        // 向插件运行时注入服务端点解析器，使 TrafficMirror 等异步插件原生支持 lb:// / lbs:// 目标
        struct LbMirrorResolver {
            lb_registry: Arc<LoadBalancerRegistry>,
        }
        impl galax_plugin::ServiceEndpointResolver for LbMirrorResolver {
            fn resolve_service_base_url(&self, service: &str, is_tls: bool) -> Option<String> {
                let lb = self.lb_registry.get_ready(service)?;
                let (node, _) = lb.select_primary(None)?;
                let addr = node.socket_addr(is_tls)?;
                let scheme = if is_tls { "https" } else { "http" };
                Some(format!("{}://{}", scheme, addr))
            }
        }
        galax_plugin::register_service_resolver(Arc::new(LbMirrorResolver {
            lb_registry: lb_registry.clone(),
        }));

        let engine = ProxyEngine {
            state: Arc::new(ArcSwap::new(Arc::new(state))),
            lb_registry,
            session_registry: Arc::new(galax_mcp::SessionRegistry::new()),
            base_config: Arc::new(ArcSwap::new(Arc::new(initial_config))),
            global_timeouts,
            dns_cache,
            dns_inflight: Arc::new(DashMap::new()),
            shutdown: CancellationToken::new(),
            ready: Arc::new(AtomicBool::new(false)),
        };

        let control = Arc::new(ControlPlane {
            discovered_services: Arc::new(ArcSwap::new(Arc::new(HashSet::new()))),
            last_synced_discovery: Arc::new(parking_lot::Mutex::new(None)),
            state_mutex: Arc::new(tokio::sync::Mutex::new(())),
            discovery_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            rebuild_fail_count: Arc::new(AtomicU64::new(0)),
            config_store: Arc::new(RwLock::new(None)),
            config_store_notify: Arc::new(tokio::sync::Notify::new()),
            default_cert_paths,
            plugin_instance_cache,
            pending_dirty_mask: Arc::new(parking_lot::Mutex::new(ChangeMask::default())),
            discovery,
        });

        Ok(Self { engine, control })
    }

    /// 构造仅包含数据面热路径句柄的轻量化 [`ProxyEngine`]。
    pub fn proxy_engine(&self) -> ProxyEngine {
        self.engine.clone()
    }

    /// 触发全网关优雅停机（取消根停机令牌并清理 SSE 会话）。
    pub fn shutdown(&self) {
        self.engine.shutdown.cancel();
        self.engine.session_registry.shutdown();
    }

    /// 热更新全局默认超时基线，并持 `state_mutex` 重建完整路由快照后一次提交。
    ///
    /// # Errors
    /// 路由快照重建失败时保留旧超时基线与旧状态，并登记待重试脏维度。
    pub async fn update_global_timeouts(&self, tc: &TimeoutConfig) -> Result<()> {
        let _guard = self.control.state_mutex.lock().await;
        let new_global = GlobalTimeouts::from_config(tc);
        let base = self.engine.base_config.load_full();
        let current = self.engine.state.load_full();
        let mut next = (*current).clone();
        let explicit_routes = builder::collect_explicit_routes(&base);
        let rebuilt_registry = match RouteRegistry::with_payload(explicit_routes, |route| {
            let plugins = current
                .route_registry
                .entries()
                .get(&route.id)
                .map(|e| e.data.plugins.clone())
                .unwrap_or_else(|| current.global_plugin_chain.clone());
            Ok(CompiledRoute {
                plugins,
                peer_policy: PrecomputedPeerPolicy::from_route(route, &base.services, &new_global),
                lb: builder::resolve_compiled_lb(route, &self.engine.lb_registry),
                route_label: Arc::from(route.id.as_str()),
                direct_target: builder::preparse_direct_target(route),
            })
        }) {
            Ok(registry) => registry,
            Err(e) => return Err(e.context("重建全局超时路由快照失败")),
        };
        next.route_registry = Arc::new(rebuilt_registry);
        let mut next_dyn = HashMap::with_capacity(current.dynamic_routes.len());
        for (svc, entry) in current.dynamic_routes.iter() {
            next_dyn.insert(
                svc.clone(),
                Arc::new(RouteEntry {
                    route: entry.route.clone(),
                    data: CompiledRoute {
                        plugins: entry.data.plugins.clone(),
                        peer_policy: PrecomputedPeerPolicy::from_route(
                            &entry.route,
                            &base.services,
                            &new_global,
                        ),
                        lb: builder::resolve_compiled_lb(&entry.route, &self.engine.lb_registry),
                        route_label: entry.data.route_label.clone(),
                        direct_target: entry.data.direct_target.clone(),
                    },
                }),
            );
        }
        next.dynamic_routes = Arc::new(next_dyn);
        self.engine.global_timeouts.store(Arc::new(new_global));
        self.engine.state.store(Arc::new(next));
        Ok(())
    }

    /// 是否存在等待下一次配置事件驱动重试的脏维度。
    pub fn has_pending_dirty(&self) -> bool {
        !self.control.pending_dirty_mask.lock().is_empty()
    }

    /// 读取 [`try_build_state`] 失败累计次数
    pub fn rebuild_fail_count(&self) -> u64 {
        self.control.rebuild_fail_count.load(Ordering::Relaxed)
    }

    /// 标记网关已完成权威配置提交并可用于数据面流量。
    pub fn mark_ready(&self) {
        self.engine.ready.store(true, Ordering::Release);
    }

    /// 网关是否已完成至少一次有效配置提交。
    pub fn is_ready(&self) -> bool {
        self.engine.ready.load(Ordering::Acquire)
    }

    /// 当前生效路由总数
    pub fn route_count(&self) -> usize {
        let state = self.engine.state.load();
        state.route_registry.route_count() + state.dynamic_routes.len()
    }

    /// 注册当前生效的动态配置
    pub fn set_config_store(&self, store: Arc<dyn ConfigStore>) {
        *self.control.config_store.write() = Some(store);
        self.control.config_store_notify.notify_waiters();
    }

    /// 获取当前生效的动态配置
    pub fn config_store(&self) -> Option<Arc<dyn ConfigStore>> {
        self.control.config_store.read().clone()
    }

    /// 获取配置仓库就绪通知器
    pub fn config_store_notify(&self) -> &tokio::sync::Notify {
        &self.control.config_store_notify
    }
}
