use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use parking_lot::RwLock;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use galax_common::{DiscoveryConfig, RuntimeConfig, ServiceName, TimeoutConfig};
use galax_config::{ChangeMask, ConfigStore};
use galax_discovery::{CompositeDiscoveryClient, DiscoveryClient};
use galax_lb::{LoadBalancerRegistry, ServiceLoadBalancer};
use galax_plugin::{PluginBuildContext, ServiceEndpointResolver};
use galax_router::{RouteEntry, RouteRegistry};

use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};

mod builder;
mod coordinator;
mod lifecycle;
mod mcp;

#[cfg(test)]
mod tests;

pub use builder::{PluginChain, collect_active_plugin_keys};
pub use lifecycle::LifecycleState;
pub use mcp::run_mcp_refresh_loop;

/// 网关实例级负载均衡端点解析器，仅服务于插件构建上下文。
struct LbMirrorResolver {
    lb_registry: Arc<LoadBalancerRegistry>,
}

impl ServiceEndpointResolver for LbMirrorResolver {
    fn resolve_service_base_url(&self, service: &str, is_tls: bool) -> Option<String> {
        let lb = self.lb_registry.get_ready(service)?;
        let (node, _) = lb.select_primary(None)?;
        let addr = node.socket_addr(is_tls)?;
        let scheme = if is_tls { "https" } else { "http" };
        Some(format!("{}://{}", scheme, addr))
    }
}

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
    pub(crate) state: Arc<ArcSwap<GatewayState>>,
    pub(crate) lb_registry: Arc<LoadBalancerRegistry>,
    pub(crate) session_registry: Arc<galax_mcp::SessionRegistry>,
    pub(crate) dns_cache: mini_moka::sync::Cache<Arc<str>, crate::proxy::peer::DnsCacheEntry>,
    /// Direct DNS 解析 SingleFlight 在途表，防止缓存过期瞬间并发击穿系统 resolver
    pub(crate) dns_inflight: Arc<DashMap<Arc<str>, Arc<Notify>>>,
    pub(crate) lifecycle: lifecycle::Lifecycle,
}

impl ProxyEngine {
    /// 获取网关根停机取消令牌的克隆句柄。
    pub fn shutdown_token(&self) -> CancellationToken {
        self.lifecycle.shutdown_token()
    }

    /// 返回当前生命周期状态。
    pub fn lifecycle_state(&self) -> LifecycleState {
        self.lifecycle.state()
    }
}

pub(crate) use builder::{
    PluginInstanceCache, PrefetchedOpenapi, SelectiveRebuildParams, build_dynamic_routes,
    try_build_state, try_rebuild_state_selective,
};

/// MCP 路由的统一 id:所有 mcp_services 共享一条 catch-all 路由。
pub(crate) const MCP_ROUTE_ID: &str = "__mcp_servers__";

/// 网关数据面运行时快照。
///
/// 路由、插件、TLS、MCP、基础配置与全局超时全部来自同一版本；任何数据面请求都应
/// 从同一个快照读取这些信息，避免热更新期间出现新配置与旧路由并存的撕裂窗口。
#[derive(Clone)]
pub(crate) struct GatewayState {
    pub(crate) route_registry: Arc<RouteRegistry<CompiledRoute>>,
    /// 自动发现衍生的兜底路由（service_name -> 编译期路由条目），与显式路由树分离，服务上下线不触发主路由树重建
    pub(crate) dynamic_routes: Arc<HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>>,
    /// 仅含全局插件的预编译流水线，供自动发现兜底路由共享
    pub(crate) global_plugin_chain: PluginChain,
    pub(crate) tls_cert_manager: Arc<crate::tls::TlsCertificateManager>,
    /// MCP 注册表、自定义路径、统一前缀与 SSE 模式的单一不可变快照。
    pub(crate) mcp: Arc<galax_mcp::McpGatewaySnapshot>,
    /// 与当前路由快照同版本的数据面基础配置。
    pub(crate) base_config: Arc<RuntimeConfig>,
    /// 与当前路由快照同版本的全局超时基线。
    pub(crate) global_timeouts: GlobalTimeouts,
}

/// 控制面协调状态（仅由后台控制面与控制台使用，彻底隔离于数据面热路径）。
pub(crate) struct ControlPlane {
    pub(super) discovered_services: Arc<ArcSwap<HashSet<ServiceName>>>,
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
    engine: ProxyEngine,
    /// 控制面协调状态
    control: Arc<ControlPlane>,
}

impl Gateway {
    /// 创建一个新的网关实例。
    pub fn new(
        lb_registry: Arc<LoadBalancerRegistry>,
        initial_config: RuntimeConfig,
        timeout_config: TimeoutConfig,
        default_cert_paths: Option<(String, String)>,
    ) -> Result<Self> {
        let global_timeouts_val = GlobalTimeouts::from_config(&timeout_config);

        let default_paths = default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()));
        let plugin_instance_cache = PluginInstanceCache::with_context(PluginBuildContext::new(
            Some(Arc::new(LbMirrorResolver {
                lb_registry: lb_registry.clone(),
            })),
        ));
        let initial_config = Arc::new(initial_config);
        let (state, route_count) = try_build_state(
            initial_config,
            &HashSet::new(),
            default_paths,
            &PrefetchedOpenapi::new(),
            &plugin_instance_cache,
            &global_timeouts_val,
            &lb_registry,
        )?;
        crate::metrics::ROUTES_COUNT.set(route_count as i64);

        let dns_cache = mini_moka::sync::Cache::builder()
            .max_capacity(1024)
            .time_to_live(Duration::from_secs(30))
            .build();

        let discovery = Arc::new(CompositeDiscoveryClient::new(vec![]));
        if lb_registry.discovery_client().is_none() {
            lb_registry.set_discovery_client(discovery.clone() as Arc<dyn DiscoveryClient>);
        }

        let engine = ProxyEngine {
            state: Arc::new(ArcSwap::new(Arc::new(state))),
            lb_registry,
            session_registry: Arc::new(galax_mcp::SessionRegistry::new()),
            dns_cache,
            dns_inflight: Arc::new(DashMap::new()),
            lifecycle: lifecycle::Lifecycle::new(),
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

    /// 获取网关全局停机取消令牌。
    pub fn shutdown_token(&self) -> CancellationToken {
        self.engine.shutdown_token()
    }

    /// 创建始终读取最新运行时快照的 TLS 证书回调。
    pub fn tls_acceptor(&self) -> crate::tls::GatewayTlsAcceptor {
        crate::tls::GatewayTlsAcceptor::new(self.engine.state.clone())
    }

    /// 获取当前 MCP 运行时快照，供管理面只读展示。
    pub fn mcp_snapshot(&self) -> Arc<galax_mcp::McpGatewaySnapshot> {
        self.engine.state.load().mcp.clone()
    }

    /// 获取当前活跃负载均衡器快照，供管理面查询健康状态。
    pub fn active_balancers(&self) -> HashMap<String, Arc<ServiceLoadBalancer>> {
        self.engine.lb_registry.active_balancers()
    }

    /// 获取服务发现控制面客户端，供健康检查和动态路由等控制面任务共享。
    pub fn discovery_client(&self) -> Arc<CompositeDiscoveryClient> {
        self.control.discovery.clone()
    }

    /// 进入优雅停机状态，拒绝新请求并清理 SSE 会话。
    pub fn shutdown(&self) {
        self.engine.lifecycle.begin_drain();
        self.engine.lb_registry.shutdown();
        self.engine.session_registry.shutdown();
    }

    /// 将网关标记为不可恢复故障，拒绝新请求并清理 SSE 会话。
    pub fn fail(&self) {
        self.engine.lifecycle.fail();
        self.engine.lb_registry.shutdown();
        self.engine.session_registry.shutdown();
    }

    /// 热更新全局默认超时基线，并持 `state_mutex` 重建完整路由快照后一次提交。
    ///
    /// # Errors
    /// 路由快照重建失败时保留旧超时基线与旧状态，并登记待重试脏维度。
    pub async fn update_global_timeouts(&self, tc: &TimeoutConfig) -> Result<()> {
        let _guard = self.control.state_mutex.lock().await;
        let new_global = GlobalTimeouts::from_config(tc);
        let current = self.engine.state.load_full();
        let base = current.base_config.clone();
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
        next.global_timeouts = new_global;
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
        let _ = self.engine.lifecycle.mark_ready();
    }

    /// 网关是否已完成至少一次有效配置提交。
    pub fn is_ready(&self) -> bool {
        self.engine.lifecycle.state().accepts_requests()
    }

    /// 返回当前生命周期状态。
    pub fn lifecycle(&self) -> LifecycleState {
        self.engine.lifecycle.state()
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
