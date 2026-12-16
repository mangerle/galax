use std::collections::{HashMap, HashSet};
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
use galax_model::{DiscoveryConfig, RuntimeConfig, ServiceName, TimeoutConfig};
use galax_plugin::{PluginBuildContext, ServiceEndpointResolver};

use crate::proxy::timeout::GlobalTimeouts;
use crate::resources::GatewayResources;

mod builder;
mod coordinator;
mod generation;
mod lifecycle;

#[cfg(test)]
mod tests;

pub(crate) use builder::{
    CompiledGeneration, DynamicRoutesParams, FullBuildParams, PluginInstanceCache,
    PrefetchedOpenapi, SelectiveRebuildParams, build_dynamic_routes, collect_active_plugin_keys,
    try_build_state, try_rebuild_state_selective,
};
pub use generation::{CompiledDirectTarget, CompiledLbBinding, CompiledRoute, RouteExecutor};
pub(crate) use generation::{
    ControlConfigSnapshot, DefaultPeerPolicies, GatewayGeneration, GatewayGenerationRuntime,
    GenerationParts, GenerationPatch, MCP_ROUTE_ID, PolicySnapshot, ProtocolPeerPolicies,
    RouteSnapshot, ServiceRuntimePolicy,
};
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
        self.state.load().runtime().lb_registry.clone()
    }

    /// 返回当前代际的 MCP 会话注册表句柄。
    pub(crate) fn session_registry(&self) -> Arc<galax_mcp::SessionRegistry> {
        self.state.load().runtime().session_registry.clone()
    }

    /// 返回当前代际的发现客户端句柄。
    pub(crate) fn discovery_client_handle(&self) -> Arc<CompositeDiscoveryClient> {
        self.state.load().runtime().discovery.clone()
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

/// 控制面协调状态（仅由后台控制面与控制台使用，彻底隔离于数据面热路径）。
pub(crate) struct ControlPlane {
    pub(super) discovered_services: Arc<ArcSwap<HashSet<ServiceName>>>,
    pub(super) synced_discovery_sources: Arc<parking_lot::Mutex<HashMap<String, DiscoveryConfig>>>,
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
        });
        let initial_config = Arc::new(initial_config);
        let discovered = HashSet::new();
        let prefetched = PrefetchedOpenapi::new();
        let (initial, route_count) = try_build_state(FullBuildParams {
            base_config: initial_config,
            discovered: &discovered,
            default_cert_paths: default_paths,
            prefetched: &prefetched,
            instance_cache: &plugin_instance_cache,
            global_timeouts: &global_timeouts_val,
            lb_registry: &lb_registry,
            runtime,
        })?;
        plugin_instance_cache.commit_staged(initial.staged_plugins);
        let state = initial.generation;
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
            synced_discovery_sources: Arc::new(parking_lot::Mutex::new(HashMap::new())),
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
        let current_for_derive = current.clone();
        let rebuild_result = tokio::task::spawn_blocking(move || {
            builder::build_timeout_update_patch(&current, new_global)
        })
        .await;
        let patch = match rebuild_result {
            Ok(patch) => patch,
            Err(error) => {
                return Err(anyhow::anyhow!("全局超时策略编译任务 join 失败: {error}"));
            }
        };
        self.engine
            .state
            .store(Arc::new(current_for_derive.derive(patch)));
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
        state.route_registry().route_count() + state.dynamic_routes().len()
    }

    /// 返回当前运行快照已应用的实例内本地修订号。
    pub fn applied_local_revision(&self) -> u64 {
        self.engine.state.load().applied_local_revision()
    }

    /// 返回当前 MCP 只读快照。
    pub fn mcp_snapshot(&self) -> Arc<McpGatewaySnapshot> {
        self.engine.state.load().mcp().clone()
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
        self.engine.state.load().control_meta().clone()
    }
}
