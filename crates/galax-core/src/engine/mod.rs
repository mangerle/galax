use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use prometheus::proto::MetricFamily;
use tokio_util::sync::CancellationToken;

use galax_discovery::{CompositeDiscoveryClient, DiscoveryClient};
use galax_lb::{LoadBalancerRegistry, ServiceLoadBalancer};
use galax_mcp::McpGatewaySnapshot;
use galax_model::{RedisConfig, RuntimeConfig, TimeoutConfig, TracingConfig};
use galax_plugin::{PluginBuildContext, RedisService, ServiceEndpointResolver};

use coordinator::{ControlPlaneCoordinator, LockedCommitOutcome};

use crate::control::ManagedBackgroundTask;
use crate::control::health_probe::PingoraHealthProbeFactory;
use crate::l4::L4Snapshot;
use crate::otlp_exporter::TracingRuntime;
use crate::proxy::dns::DnsResolver;
use crate::proxy::timeout::GlobalTimeouts;
use crate::resources::GatewayResources;

mod apply_status;
mod build_error;
mod builder;
mod coordinator;
mod generation;
mod lifecycle;
mod upstream_tls;

#[cfg(test)]
mod tests;

pub(crate) use build_error::BuildError;
pub(crate) use builder::{
    CompiledGeneration, DynamicRoutesParams, FullBuildParams, PluginCacheGcPlan,
    PluginInstanceCache, PrefetchedOpenapi, SelectiveRebuildParams, build_dynamic_routes,
    try_build_state, try_rebuild_state_selective,
};
pub use generation::{
    CompiledDirectTarget, CompiledLbBinding, CompiledRoute, RouteTimeoutSlot, ServiceSlot,
};
pub(crate) use generation::{
    CompiledTarget, CompiledUpstream, ControlConfigSnapshot, DefaultPeerPolicies,
    GatewayGeneration, GatewayGenerationRuntime, GenerationParts, GenerationPatch, MCP_ROUTE_ID,
    PolicySnapshot, ProtocolPeerPolicies, RouteSnapshot, RouteSnapshotParts, ServiceRuntimePolicy,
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
    /// 原生 L4 路由独立无锁快照通道（解耦 L4 代理对 L7 `GatewayGeneration` 的依赖）。
    pub(crate) l4_snapshot: Arc<ArcSwap<L4Snapshot>>,
    /// ACME HTTP-01 临时挑战独立无锁表（与 TLS 证书与 L7 路由解耦）。
    pub(crate) acme_challenges: Arc<ArcSwap<HashMap<String, String>>>,
    /// 当前网关实例独有的预算、缓存与后续指标资源。
    pub(crate) resources: Arc<GatewayResources>,
    /// L7/L4 共享的异步 DNS 解析器（带 TTL、负缓存与 SingleFlight）。
    pub(crate) dns: Arc<DnsResolver>,
    /// 分布式链路追踪运行时（关闭时零额外分配与网络开销）。
    pub(crate) tracing: Arc<TracingRuntime>,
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

/// 网关运行时：由只读数据面 [`ProxyEngine`] 与控制面 [`ControlPlaneCoordinator`] 组合而成。
#[derive(Clone)]
pub struct Gateway {
    /// 轻量化数据面代理引擎
    engine: ProxyEngine,
    /// 控制面协调器（统一承载控制面锁、脏维度与发现同步状态）
    control: Arc<ControlPlaneCoordinator>,
}

impl Gateway {
    /// 创建一个新的网关实例。
    ///
    /// # 设计原理（Why）
    /// 负载均衡注册表由 Gateway 内部独占创建并注入唯一的 `CompositeDiscoveryClient`，
    /// 外部通过 [`Gateway::lb_registry`] 获取共享句柄。相比接收外部注册表再运行期
    /// `bail!` 检查是否已预注入发现客户端，该构造方式从 API 层面消除了“预注入外部
    /// 发现客户端”的非法状态，避免组合根出现两阶段 Injection 时序约束。
    ///
    /// # Errors
    /// 初始配置路由/插件/TLS 编译失败或 Prometheus 指标注册失败时返回错误。
    pub fn new(
        initial_config: RuntimeConfig,
        timeout_config: TimeoutConfig,
        default_cert_paths: Option<(String, String)>,
    ) -> Result<Self> {
        let (gateway, _) = Self::new_with_tracing(
            initial_config,
            timeout_config,
            default_cert_paths,
            &TracingConfig::default(),
        )?;
        Ok(gateway)
    }

    /// 创建网关实例并按启动配置初始化 W3C `traceparent` 与可选 OTLP 后台导出任务。
    ///
    /// # Errors
    /// 初始配置路由/插件/TLS 编译失败或 Prometheus 指标注册失败时返回错误。
    pub fn new_with_tracing(
        initial_config: RuntimeConfig,
        timeout_config: TimeoutConfig,
        default_cert_paths: Option<(String, String)>,
        tracing_config: &TracingConfig,
    ) -> Result<(Self, Option<ManagedBackgroundTask>)> {
        let (gateway, tracing_task, _redis_task) = Self::new_with_infra(
            initial_config,
            timeout_config,
            default_cert_paths,
            tracing_config,
            &RedisConfig::default(),
        )?;
        Ok((gateway, tracing_task))
    }

    /// 创建网关实例并按启动配置初始化链路追踪导出与可选 Redis 分布式后端维护任务。
    ///
    /// # Errors
    /// Redis 配置非法、初始配置路由/插件/TLS 编译失败或 Prometheus 指标注册失败时返回错误。
    pub fn new_with_infra(
        initial_config: RuntimeConfig,
        timeout_config: TimeoutConfig,
        default_cert_paths: Option<(String, String)>,
        tracing_config: &TracingConfig,
        redis_config: &RedisConfig,
    ) -> Result<(
        Self,
        Option<ManagedBackgroundTask>,
        Option<ManagedBackgroundTask>,
    )> {
        let global_timeouts_val = GlobalTimeouts::from_config(&timeout_config);
        let (tracing, otlp_worker) = TracingRuntime::from_config(tracing_config);
        let tracing_task: Option<ManagedBackgroundTask> = otlp_worker.map(|worker| {
            Box::new(move |shutdown| {
                let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> =
                    Box::pin(worker.run(shutdown));
                fut
            }) as ManagedBackgroundTask
        });
        let (redis_backend, redis_task) = crate::redis::RedisBackend::from_config(redis_config)
            .context("初始化 Redis 分布式后端失败")?;
        let resources =
            Arc::new(GatewayResources::try_new().context("初始化网关实例级 Prometheus 指标失败")?);
        let lb_registry = Arc::new(
            LoadBalancerRegistry::default().with_probe_factory(Arc::new(PingoraHealthProbeFactory)),
        );

        let default_paths = default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()));
        let mut build_ctx = PluginBuildContext::new(Some(Arc::new(LbMirrorResolver {
            lb_registry: lb_registry.clone(),
        })))
        .with_body_budget(resources.body_budget.clone())
        .with_response_cache(resources.response_cache.clone());
        if let Some(redis) = redis_backend {
            let redis_svc: Arc<dyn RedisService> = redis;
            build_ctx = build_ctx.with_redis(redis_svc);
        }
        let plugin_instance_cache = PluginInstanceCache::with_context(build_ctx);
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

        let l4_snapshot = Arc::new(ArcSwap::from(initial.l4_snapshot));
        let acme_challenges = Arc::new(ArcSwap::from(initial.acme_challenges));
        let engine = ProxyEngine {
            state: Arc::new(ArcSwap::new(Arc::new(state))),
            l4_snapshot,
            acme_challenges,
            resources,
            dns: Arc::new(DnsResolver::new()),
            tracing,
            lifecycle: lifecycle::Lifecycle::new(),
        };

        let control = Arc::new(ControlPlaneCoordinator::new(default_cert_paths));
        let gateway = Self { engine, control };
        gateway.refresh_route_metrics_liveness(&gateway.engine.state.load());

        Ok((gateway, tracing_task, redis_task))
    }

    /// 构造仅包含数据面热路径句柄的轻量化 [`ProxyEngine`]。
    pub fn proxy_engine(&self) -> ProxyEngine {
        self.engine.clone()
    }

    /// 返回当前代际的负载均衡注册表共享句柄（由 Gateway 独占创建并注入内部发现客户端）。
    pub fn lb_registry(&self) -> Arc<LoadBalancerRegistry> {
        self.engine.lb_registry()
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

    /// 热更新全局默认超时基线，持协调器状态写锁编译策略补丁并派生提交新代际。
    ///
    /// # Errors
    /// 策略补丁编译任务异常退出时保留旧超时基线与旧状态。
    pub(crate) async fn update_global_timeouts(&self, tc: &TimeoutConfig) -> Result<()> {
        let new_global = GlobalTimeouts::from_config(tc);
        // 策略编译在状态锁外执行，提交时通过乐观基础代际校验 + 冲突重试，
        // 避免大路由表编译期间长期阻塞配置提交与发现路由更新。
        for attempt in 0..3 {
            let current = self.engine.state.load_full();
            let compile_base = Arc::clone(&current);
            let compile_global = new_global.clone();
            let patch = tokio::task::spawn_blocking(move || {
                builder::build_timeout_update_patch(&compile_base, compile_global)
            })
            .await
            .map_err(|error| anyhow::anyhow!("全局超时策略编译任务 join 失败: {error}"))?;
            let outcome = self
                .control
                .commit_if_base_current(&self.engine.state, &current, |base| {
                    let next_l4 = Arc::new(
                        self.engine
                            .l4_snapshot
                            .load()
                            .with_connect_timeout(new_global.connect),
                    );
                    let next_state = Arc::new(base.derive(patch));
                    self.engine.l4_snapshot.store(next_l4);
                    self.engine.state.store(next_state);
                    LockedCommitOutcome::Committed(())
                })
                .await;
            match outcome {
                LockedCommitOutcome::Committed(()) => return Ok(()),
                LockedCommitOutcome::Conflict => {
                    log::debug!(
                        "全局超时策略提交期间代际已更新，重新编译并提交 [attempt={}]",
                        attempt + 1
                    );
                }
                LockedCommitOutcome::Stale => {
                    return Err(anyhow::anyhow!("全局超时策略提交被判定为陈旧事件"));
                }
            }
        }
        Err(anyhow::anyhow!(
            "全局超时策略提交连续遇到并发代际更新，请稍后重试"
        ))
    }

    /// 是否存在等待下一次配置事件驱动重试的脏维度。
    pub(crate) fn has_pending_dirty(&self) -> bool {
        self.control.has_pending_dirty()
    }

    /// 读取 [`try_build_state`] 失败累计次数
    pub fn rebuild_fail_count(&self) -> u64 {
        self.control.rebuild_fail_count()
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

    /// 订阅数据面实时流量透视事件流（RAII 守卫自动管理活跃订阅数，无订阅时数据面零开销）。
    pub fn subscribe_tap(&self) -> crate::TapSubscription {
        self.engine.resources.tap.subscribe()
    }

    /// 记录一次入站 PROXY protocol 拒绝事件（`layer`: `https`/`l4`；`reason`: `missing_peer`/`untrusted`/`parse_error`）。
    pub fn record_proxy_protocol_rejection(&self, layer: &'static str, reason: &'static str) {
        self.engine
            .resources
            .metrics
            .record_proxy_protocol_rejection(layer, reason);
    }

    /// 构造多端口共享的原生 L4 TCP / TLS SNI 透传代理应用（直读独立无锁 `ArcSwap<L4Snapshot>`）。
    pub fn l4_proxy_app(&self) -> crate::L4ProxyApp {
        let lb_registry = Arc::clone(&self.engine.state.load().runtime().lb_registry);
        crate::L4ProxyApp::with_shared_runtime(
            Arc::clone(&self.engine.l4_snapshot),
            lb_registry,
            Arc::clone(&self.engine.dns),
            Arc::clone(&self.engine.resources.metrics),
        )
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
