use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwap;
use dashmap::DashMap;
use prometheus::proto::MetricFamily;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use galax_config::ChangeMask;
use galax_discovery::{CompositeDiscoveryClient, DiscoveryClient};
use galax_lb::{LoadBalancerRegistry, ServiceLoadBalancer};
use galax_mcp::McpGatewaySnapshot;
use galax_model::{
    DiscoveryConfig, LbPolicy, McpServiceConfig, PluginDefinition, RuntimeConfig, ServiceConfig,
    ServiceName, TimeoutConfig, UpstreamProtocol,
};
use galax_plugin::{PluginBuildContext, ServiceEndpointResolver};
use galax_router::{RouteEntry, RouteRegistry};

use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};
use crate::resources::GatewayResources;

mod builder;
mod coordinator;
mod lifecycle;

#[cfg(test)]
mod tests;

pub use builder::PluginChain;
pub(crate) use builder::collect_active_plugin_keys;
pub use lifecycle::LifecycleState;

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

/// 单个运行代际固定的负载均衡绑定。
///
/// 策略在快照编译时固化，后续基准策略热更新不会改变旧代际的选择语义；LB 实例本身仍
/// 跨代际共享节点、健康状态和连接计数，避免热更新破坏基础设施运行态。
#[derive(Clone)]
pub struct CompiledLbBinding {
    pub lb: Option<Arc<ServiceLoadBalancer>>,
    pub policy: LbPolicy,
}

/// 编译期固化的路由运行期执行快照：聚合预分桶插件流水线、预计算 Peer 策略、
/// 可选预绑定负载均衡器句柄、预解析直连目标、路由指标标签与惰性指标缓存。
/// 单个路由的编译期执行载荷（仅含路由自身属性，与服务级策略和 LB 实例解耦）。
///
/// 通过将 `peer_policy` 与 `lb` 移出路由树、放入按服务索引的 [`ServiceRuntimePolicy`]，
/// 修改服务超时或全局超时不再触发十万/百万级显式路由重编译，同时缩减单条路由常驻内存。
#[derive(Clone)]
pub struct CompiledRoute {
    /// 编译期确定的协议执行器。数据面不再读取路由目标做运行时协议判定。
    pub executor: RouteExecutor,
    pub plugins: PluginChain,
    pub direct_target: Option<CompiledDirectTarget>,
    /// `LoadBalance` 目标在 [`GatewayGeneration::service_policies`] 中的永久槽位，
    /// 热路径通过 O(1) 切片索引直取，彻底消除每请求 `HashMap<String, _>` 查表。
    pub service_slot: Option<u32>,
    /// 显式配置了 `route.timeout` 的路由在 [`GatewayGeneration::route_timeout_policies`]
    /// 中的预合并超时槽位，避免在数据面现场重算四级超时。
    pub timeout_slot: Option<u32>,
    pub metrics: crate::metrics::RouteMetricCache,
}

/// 单个服务在当前运行代际的编译期运行时策略（LB 绑定、服务超时与三协议预计算策略）。
///
/// 与 [`RouteRegistry<CompiledRoute>`] 正交存储，使服务超时、LB 策略或全局超时变更
/// 可在亚毫秒内完成快照切换，无需克隆或重建显式路由注册表。
#[derive(Clone)]
pub(crate) struct ServiceRuntimePolicy {
    pub(crate) lb: CompiledLbBinding,
    pub(crate) timeout: Option<TimeoutConfig>,
    pub(crate) peer_policies: ProtocolPeerPolicies,
}

impl ServiceRuntimePolicy {
    /// 按协议和 WebSocket 标识返回零拷贝的预计算 Peer 策略引用。
    #[inline]
    pub(crate) fn peer_policy_for(
        &self,
        protocol: UpstreamProtocol,
        is_ws: bool,
    ) -> &PrecomputedPeerPolicy {
        self.peer_policies.for_protocol(protocol, is_ws)
    }
}

/// 三协议（HTTP/1.x、HTTP/2、WebSocket）预计算 Peer 策略集合。
///
/// 统一复用于全局默认策略、单服务运行时策略以及带 `route.timeout` 的预合并路由策略。
#[derive(Clone)]
pub(crate) struct ProtocolPeerPolicies {
    pub(crate) http: PrecomputedPeerPolicy,
    pub(crate) h2: PrecomputedPeerPolicy,
    pub(crate) ws: PrecomputedPeerPolicy,
}

impl ProtocolPeerPolicies {
    /// 基于「路由级 > 服务级 > 全局基线」预计算三协议 Peer 策略。
    pub(crate) fn from_timeouts(
        route_timeout: Option<&TimeoutConfig>,
        service_timeout: Option<&TimeoutConfig>,
        global: &GlobalTimeouts,
    ) -> Self {
        Self {
            http: PrecomputedPeerPolicy::from_parts(
                UpstreamProtocol::Http,
                route_timeout,
                service_timeout,
                false,
                global,
            ),
            h2: PrecomputedPeerPolicy::from_parts(
                UpstreamProtocol::Http2,
                route_timeout,
                service_timeout,
                false,
                global,
            ),
            ws: PrecomputedPeerPolicy::from_parts(
                UpstreamProtocol::WebSocket,
                route_timeout,
                service_timeout,
                true,
                global,
            ),
        }
    }

    pub(crate) fn from_global(global: &GlobalTimeouts) -> Self {
        Self::from_timeouts(None, None, global)
    }

    #[inline]
    pub(crate) fn for_protocol(
        &self,
        protocol: UpstreamProtocol,
        is_ws: bool,
    ) -> &PrecomputedPeerPolicy {
        if is_ws {
            &self.ws
        } else if protocol == UpstreamProtocol::Http2 {
            &self.h2
        } else {
            &self.http
        }
    }
}

/// 全局超时基线下的三协议默认 Peer 策略类型别名。
pub(crate) type DefaultPeerPolicies = ProtocolPeerPolicies;

/// 路由编译期生成的协议执行计划。
///
/// 协议选择只依赖不可变路由定义，因此在构建 [`CompiledRoute`] 时一次性确定；
/// 请求生命周期内仅执行该计划，避免通用代理主干反复检查 `UpstreamTarget`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteExecutor {
    Http,
    Mcp,
}

impl RouteExecutor {
    /// 根据路由目标固化协议执行器。
    pub(crate) fn for_target(target: &galax_router::UpstreamTarget) -> Self {
        match target {
            galax_router::UpstreamTarget::Mcp => Self::Mcp,
            _ => Self::Http,
        }
    }
}

/// 轻量化数据面代理引擎，实现 Pingora 的 [`pingora::proxy::ProxyHttp`] trait。
///
/// # 设计原理（Why）
/// 仅持有请求热路径所需的只读/并发安全句柄，不携带任何控制面状态、配置锁或缓存表，
/// 使 Pingora 工作线程克隆并持有的数据面对象保持极简与职责单一。
#[derive(Clone)]
pub struct ProxyEngine {
    pub(crate) state: Arc<ArcSwap<GatewayGeneration>>,
    /// 当前网关实例独有的预算、缓存与后续指标资源。
    pub(crate) resources: Arc<GatewayResources>,
    pub(crate) dns_cache: mini_moka::sync::Cache<Arc<str>, crate::proxy::dns::DnsCacheEntry>,
    /// Direct DNS 解析 SingleFlight 在途表，防止缓存过期瞬间并发击穿系统 resolver
    pub(crate) dns_inflight: Arc<DashMap<Arc<str>, Arc<Notify>>>,
    pub(crate) lifecycle: lifecycle::Lifecycle,
}

impl ProxyEngine {
    /// 返回当前代际的负载均衡注册表句柄。
    pub(crate) fn lb_registry(&self) -> Arc<LoadBalancerRegistry> {
        self.state.load().runtime.lb_registry.clone()
    }

    /// 返回当前代际的 MCP 会话注册表句柄。
    pub(crate) fn session_registry(&self) -> Arc<galax_mcp::SessionRegistry> {
        self.state.load().runtime.session_registry.clone()
    }

    /// 返回当前代际的发现客户端句柄。
    pub(crate) fn discovery_client_handle(&self) -> Arc<CompositeDiscoveryClient> {
        self.state.load().runtime.discovery.clone()
    }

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
    DynamicRoutesParams, FullBuildParams, PluginInstanceCache, PolicySlotRegistry,
    PrefetchedOpenapi, SelectiveRebuildParams, build_dynamic_routes, try_build_state,
    try_rebuild_state_selective,
};

/// MCP 路由的统一 id:所有 mcp_services 共享一条 catch-all 路由。
pub(crate) const MCP_ROUTE_ID: &str = "__mcp_servers__";

/// 网关实例内跨代际稳定、但必须随代际一并发布的运行时组件。
///
/// 这些组件承载连接、缓存、会话与订阅生命周期，不能因配置更新而重建；将其句柄纳入
/// [`GatewayGeneration`] 后，控制面只需发布一个 `ArcSwap<GatewayGeneration>`，数据面
/// 不会在请求内混用不同代际的 LB、发现源、插件缓存或 MCP 会话注册表。
pub(crate) struct GatewayGenerationRuntime {
    pub(crate) lb_registry: Arc<LoadBalancerRegistry>,
    pub(crate) discovery: Arc<CompositeDiscoveryClient>,
    pub(crate) plugin_instance_cache: PluginInstanceCache,
    pub(crate) session_registry: Arc<galax_mcp::SessionRegistry>,
    /// 跨代际稳定的服务与自定义路由超时槽位注册表，保证路由切片索引在部分更新后持续有效。
    pub(crate) policy_slots: PolicySlotRegistry,
}

/// 网关原子发布代际。
///
/// 路由、插件、TLS、MCP、LB、发现源、插件实例缓存与会话注册表句柄全部由同一个
/// `ArcSwap` 原子切换；`generation_id` 单调递增，`applied_local_revision` 记录外部
/// 控制面与服务策略共享的轻量化运行期元数据快照（剥离全量 `routes` 定义列表）。
///
/// 显式路由已编译并驻留于 [`RouteRegistry`]，若在 `GatewayGeneration` 中继续保留
/// 一份未经编译的 `Vec<RouteDefinition>`，会在十万/百万级路由场景白白双倍占用
/// 数百 MB 堆内存；因此运行态快照仅保留服务定义、全局插件、发现源与 MCP 服务元数据。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ControlConfigSnapshot {
    pub(crate) global_plugins: Vec<PluginDefinition>,
    pub(crate) services: BTreeMap<String, ServiceConfig>,
    pub(crate) discovery_sources: Vec<DiscoveryConfig>,
    pub(crate) mcp_services: Vec<McpServiceConfig>,
}

impl ControlConfigSnapshot {
    pub(crate) fn from_runtime_config(config: &RuntimeConfig) -> Self {
        Self {
            global_plugins: config.global_plugins.clone(),
            services: config.services.clone(),
            discovery_sources: config.discovery_sources.clone(),
            mcp_services: config.mcp_services.clone(),
        }
    }
}

/// 数据面代际快照：封装了路由树、动态兜底路由、编译期服务策略、TLS、MCP、
/// 全局默认 Peer 策略、控制面元信息以及实例内本地修订号。
/// 请求一次 load 后固定使用同代际组件，避免热更新撕裂窗口。
#[derive(Clone)]
pub(crate) struct GatewayGeneration {
    /// 当前数据面代际编号，仅用于观测和测试，不参与配置回滚。
    pub(crate) generation_id: u64,
    /// 本代际共享的 LB、发现、插件缓存与 MCP 会话组件。
    pub(crate) runtime: Arc<GatewayGenerationRuntime>,
    pub(crate) route_registry: Arc<RouteRegistry<CompiledRoute>>,
    /// 自动发现衍生的兜底路由（service_name -> 编译期路由条目），与显式路由树分离，服务上下线不触发主路由树重建
    pub(crate) dynamic_routes: Arc<HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>>,
    /// 按永久 `service_slot` 连续切片索引的编译期运行时策略（LB 绑定与三协议预计算超时），与路由树正交解耦
    pub(crate) service_policies: Arc<[ServiceRuntimePolicy]>,
    /// 按永久 `timeout_slot` 连续切片索引的路由级覆盖超时预合并策略
    pub(crate) route_timeout_policies: Arc<[ProtocolPeerPolicies]>,
    /// 全局默认三协议 Peer 策略快照
    pub(crate) default_peer_policies: DefaultPeerPolicies,
    /// 仅含全局插件的预编译流水线，供自动发现兜底路由共享
    pub(crate) global_plugin_chain: PluginChain,
    pub(crate) tls_cert_manager: Arc<crate::tls::TlsCertificateManager>,
    /// MCP 注册表、自定义路径、统一前缀与 SSE 模式的单一不可变快照。
    pub(crate) mcp: Arc<galax_mcp::McpGatewaySnapshot>,
    /// 与当前路由快照同版本的轻量化控制面元信息（不含全量 `routes` 列表）。
    pub(crate) control_meta: Arc<ControlConfigSnapshot>,
    /// 与当前路由快照同版本的全局超时基线。
    pub(crate) global_timeouts: GlobalTimeouts,
    /// 当前运行快照已应用的实例内本地修订号；0 表示尚未消费带序号的外部事件。
    pub(crate) applied_local_revision: u64,
}

impl GatewayGeneration {
    /// 按 `CompiledRoute.service_slot`执行 O(1) 无锁切片查找服务运行时策略。
    #[inline]
    pub(crate) fn service_policy_by_slot(&self, slot: u32) -> Option<&ServiceRuntimePolicy> {
        self.service_policies.get(slot as usize)
    }

    /// 按 `CompiledRoute.timeout_slot` 执行 O(1) 无锁切片查找路由级预合并超时策略。
    #[inline]
    pub(crate) fn route_timeout_policy_by_slot(&self, slot: u32) -> Option<&ProtocolPeerPolicies> {
        self.route_timeout_policies.get(slot as usize)
    }

    /// 按服务名查找当前代际服务策略（供 MCP 动态选点及控制面/测试检查复用）。
    pub(crate) fn service_policy_by_name(&self, name: &str) -> Option<&ServiceRuntimePolicy> {
        let slot = self.runtime.policy_slots.service_slot(name)?;
        self.service_policy_by_slot(slot)
    }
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
    pub(super) default_cert_paths: Option<(String, String)>,
    /// 热更新失败时累积待重试的脏维度掩码，防止 Store 基线推进导致永久状态漂移。
    pub(super) pending_dirty_mask: Arc<parking_lot::Mutex<ChangeMask>>,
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
        let resources =
            Arc::new(GatewayResources::try_new().context("初始化网关实例级 Prometheus 指标失败")?);

        let default_paths = default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()));
        let plugin_instance_cache = PluginInstanceCache::with_context(
            PluginBuildContext::new(Some(Arc::new(LbMirrorResolver {
                lb_registry: lb_registry.clone(),
            })))
            .with_body_budget(resources.body_budget.clone())
            .with_response_cache(resources.response_cache.clone()),
        );
        if lb_registry.discovery_client().is_some() {
            bail!(
                "LoadBalancerRegistry 已注入外部发现客户端，Gateway 必须独占并注入 CompositeDiscoveryClient"
            );
        }
        let discovery = Arc::new(CompositeDiscoveryClient::new(vec![]));
        lb_registry.set_discovery_client(discovery.clone() as Arc<dyn DiscoveryClient>);
        let session_registry = Arc::new(galax_mcp::SessionRegistry::with_queue_budget(
            resources.mcp_sse_budget.clone(),
        ));
        let runtime = Arc::new(GatewayGenerationRuntime {
            lb_registry: lb_registry.clone(),
            discovery,
            plugin_instance_cache: plugin_instance_cache.clone(),
            session_registry,
            policy_slots: PolicySlotRegistry::default(),
        });
        let initial_config = Arc::new(initial_config);
        let discovered = HashSet::new();
        let prefetched = PrefetchedOpenapi::new();
        let (state, route_count) = try_build_state(FullBuildParams {
            base_config: initial_config,
            discovered: &discovered,
            default_cert_paths: default_paths,
            prefetched: &prefetched,
            instance_cache: &plugin_instance_cache,
            global_timeouts: &global_timeouts_val,
            lb_registry: &lb_registry,
            runtime,
        })?;
        resources.metrics.routes_count.set(route_count as i64);
        resources.metrics.set_applied_local_revision(0);

        let dns_cache = mini_moka::sync::Cache::builder()
            .max_capacity(1024)
            .time_to_live(Duration::from_secs(30))
            .build();

        let engine = ProxyEngine {
            state: Arc::new(ArcSwap::new(Arc::new(state))),
            resources,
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
            default_cert_paths,
            pending_dirty_mask: Arc::new(parking_lot::Mutex::new(ChangeMask::default())),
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

    /// 进入优雅停机状态，拒绝新请求并清理 SSE 会话。
    pub fn shutdown(&self) {
        self.engine.lifecycle.begin_drain();
        self.engine.lb_registry().shutdown();
        self.engine.session_registry().shutdown();
    }

    /// 将网关标记为不可恢复故障，拒绝新请求并清理 SSE 会话。
    pub fn fail(&self) {
        self.engine.lifecycle.fail();
        self.engine.lb_registry().shutdown();
        self.engine.session_registry().shutdown();
    }

    /// 热更新全局默认超时基线，并持 `state_mutex` 重建完整路由快照后一次提交。
    ///
    /// # Errors
    /// 路由快照重建失败时保留旧超时基线与旧状态，并登记待重试脏维度。
    pub(crate) async fn update_global_timeouts(&self, tc: &TimeoutConfig) -> Result<()> {
        let _guard = self.control.state_mutex.lock().await;
        let new_global = GlobalTimeouts::from_config(tc);
        let current = self.engine.state.load_full();
        let rebuild_result = tokio::task::spawn_blocking(move || {
            builder::rebuild_state_with_timeouts(current, new_global)
        })
        .await;
        let next = match rebuild_result {
            Ok(Ok(next)) => next,
            Ok(Err(error)) => return Err(error),
            Err(error) => {
                return Err(anyhow::anyhow!("全局超时路由重建任务 join 失败: {error}"));
            }
        };
        self.engine.state.store(Arc::new(next));
        Ok(())
    }

    /// 是否存在等待下一次配置事件驱动重试的脏维度。
    pub(crate) fn has_pending_dirty(&self) -> bool {
        !self.control.pending_dirty_mask.lock().is_empty()
    }

    /// 读取 [`try_build_state`] 失败累计次数
    pub fn rebuild_fail_count(&self) -> u64 {
        self.control.rebuild_fail_count.load(Ordering::Relaxed)
    }

    /// 标记网关已完成权威配置提交并可用于数据面流量。
    pub(crate) fn mark_ready(&self) {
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

    /// 返回当前运行快照已应用的实例内本地修订号。
    pub fn applied_local_revision(&self) -> u64 {
        self.engine.state.load().applied_local_revision
    }

    /// 返回当前 MCP 只读快照。
    pub fn mcp_snapshot(&self) -> Arc<McpGatewaySnapshot> {
        self.engine.state.load().mcp.clone()
    }

    /// 汇总当前网关实例的 Prometheus 指标。
    pub fn metric_families(&self) -> Vec<MetricFamily> {
        let mut families = self.engine.resources.metrics.registry.gather();
        families.extend(self.engine.lb_registry().metrics().gather());
        families.extend(self.engine.discovery_client_handle().metrics().gather());
        families
    }

    /// 返回当前活跃负载均衡器快照。
    pub fn active_balancers(&self) -> HashMap<String, Arc<ServiceLoadBalancer>> {
        self.engine.lb_registry().active_balancers()
    }

    /// 返回控制面与控制台共享的服务发现客户端。
    pub fn discovery_client(&self) -> Arc<CompositeDiscoveryClient> {
        self.engine.discovery_client_handle()
    }

    /// 返回当前运行态轻量化控制面元信息快照。
    pub(crate) fn control_meta(&self) -> Arc<ControlConfigSnapshot> {
        self.engine.state.load().control_meta.clone()
    }
}
