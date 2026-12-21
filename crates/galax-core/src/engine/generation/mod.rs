//! 网关运行代际快照与编译期不可变数据契约。
//!
//! 按职责拆分为：
//! - [`compiled_route`]：路由编译期互斥目标与执行载荷契约；
//! - [`policy`]：强类型槽位、负载均衡绑定与三协议超时策略快照；
//! - 本模块：代际子快照装配、[`GenerationPatch`] 派生与 [`GatewayGeneration`] 只读访问器。

mod compiled_route;
mod policy;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use galax_discovery::CompositeDiscoveryClient;
use galax_grpc_transcode::GrpcTranscodeRegistry;
use galax_lb::LoadBalancerRegistry;
use galax_mcp::{McpGatewaySnapshot, SessionRegistry};
use galax_model::{
    DiscoveryConfig, McpServiceConfig, PluginDefinition, RuntimeConfig, ServiceConfig, ServiceName,
    StaticSiteConfig,
};
use galax_router::{RouteEntry, RouteRegistry};

use super::builder::{PluginChain, PluginInstanceCache, PolicySlotTable};
use crate::l4::L4Snapshot;
use crate::proxy::timeout::GlobalTimeouts;
use crate::static_site::StaticSiteRuntime;
use crate::tls::TlsCertificateManager;

pub use compiled_route::{
    CompiledDirectTarget, CompiledRoute, CompiledStaticTarget, CompiledTarget, CompiledUpstream,
    RouteExecutor,
};
pub(crate) use compiled_route::{GRPC_ROUTE_ID_PREFIX, MCP_ROUTE_ID};
pub use policy::{CompiledLbBinding, RouteTimeoutSlot, ServiceSlot};
pub(crate) use policy::{
    DefaultPeerPolicies, PolicySnapshot, ProtocolPeerPolicies, ServiceRuntimePolicy,
    UpstreamTlsConfig as CompiledUpstreamTls,
};

/// 网关实例内跨代际稳定、但必须随代际一并发布的运行时组件。
///
/// 这些组件承载连接、缓存、会话与订阅生命周期，不能因配置更新而重建；将其句柄纳入
/// [`GatewayGeneration`] 后，控制面只需发布一个 `ArcSwap<GatewayGeneration>`，数据面
/// 不会在请求内混用不同代际的 LB、发现源、插件缓存或 MCP 会话注册表。
pub(crate) struct GatewayGenerationRuntime {
    pub(crate) lb_registry: Arc<LoadBalancerRegistry>,
    pub(crate) discovery: Arc<CompositeDiscoveryClient>,
    pub(crate) plugin_instance_cache: PluginInstanceCache,
    pub(crate) session_registry: Arc<SessionRegistry>,
}

/// 控制面与服务策略共享的轻量化运行期元数据快照（剥离全量 `routes` 定义列表）。
///
/// 显式路由已编译并驻留于 [`RouteRegistry`]，若在 `GatewayGeneration` 中继续保留
/// 一份未经编译的 `Vec<RouteDefinition>`，会在十万/百万级路由场景白白双倍占用
/// 数百 MB 堆内存；因此运行态快照仅保留服务定义、全局插件、发现源与 MCP 服务元数据。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ControlConfigSnapshot {
    pub(crate) global_plugins: Arc<Vec<PluginDefinition>>,
    pub(crate) services: Arc<BTreeMap<String, ServiceConfig>>,
    pub(crate) discovery_sources: Arc<Vec<DiscoveryConfig>>,
    pub(crate) mcp_services: Arc<Vec<McpServiceConfig>>,
    /// 静态站点定义快照，用于选择性重建时判断是否复用已编译的静态站点运行视图。
    pub(crate) static_sites: Arc<Vec<StaticSiteConfig>>,
}

impl ControlConfigSnapshot {
    pub(crate) fn from_runtime_config(config: &RuntimeConfig) -> Self {
        Self {
            global_plugins: Arc::new(config.global_plugins.clone()),
            services: Arc::new(config.services.clone()),
            discovery_sources: Arc::new(config.discovery_sources.clone()),
            mcp_services: Arc::new(config.mcp_services.clone()),
            static_sites: Arc::new(config.static_sites.clone()),
        }
    }

    /// 按变更维度复用前置快照的不可变字段，仅深克隆实际发生变化的配置维度。
    pub(crate) fn selective(
        config: &RuntimeConfig,
        prev: &ControlConfigSnapshot,
        mask: galax_config::ChangeMask,
    ) -> Self {
        let full = mask.contains(galax_config::ChangeMask::FULL_RELOAD);
        let global_plugins = if full || mask.contains(galax_config::ChangeMask::GLOBAL_PLUGINS) {
            Arc::new(config.global_plugins.clone())
        } else {
            Arc::clone(&prev.global_plugins)
        };
        let services = if full || mask.contains(galax_config::ChangeMask::SERVICES) {
            Arc::new(config.services.clone())
        } else {
            Arc::clone(&prev.services)
        };
        let discovery_sources = if full || mask.contains(galax_config::ChangeMask::DISCOVERY) {
            Arc::new(config.discovery_sources.clone())
        } else {
            Arc::clone(&prev.discovery_sources)
        };
        let mcp_services = if full || mask.contains(galax_config::ChangeMask::MCP) {
            Arc::new(config.mcp_services.clone())
        } else {
            Arc::clone(&prev.mcp_services)
        };
        let static_sites = if full || mask.contains(galax_config::ChangeMask::STATIC_SITES) {
            Arc::new(config.static_sites.clone())
        } else {
            Arc::clone(&prev.static_sites)
        };
        Self {
            global_plugins,
            services,
            discovery_sources,
            mcp_services,
            static_sites,
        }
    }
}

/// 路由表子快照：显式路由树、自动发现兜底路由与全局插件链。
#[derive(Clone)]
pub(crate) struct RouteSnapshot {
    pub(crate) registry: Arc<RouteRegistry<CompiledRoute>>,
    /// 自动发现衍生的兜底路由（`service_name -> 编译期路由条目`），与显式路由树分离，服务上下线不触发主路由树重建
    pub(crate) dynamic_routes: Arc<HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>>,
    /// 仅含全局插件的预编译流水线，供自动发现兜底路由共享
    pub(crate) global_plugin_chain: PluginChain,
    /// 本代际编译期固化的静态站点运行视图；无静态站点变更时跨代际复用同一 `Arc`。
    pub(crate) static_sites: Arc<HashMap<String, Arc<StaticSiteRuntime>>>,
    /// 显式路由引用的 LB 服务名索引，随路由注册表构建/更新预计算，供提交期 LB 回收 O(1) 判断。
    pub(crate) route_lb_services: Arc<HashSet<String>>,
}

/// [`RouteSnapshot::new`] 的构造参数对象，避免子快照字段扩展后平铺过长参数列表。
pub(crate) struct RouteSnapshotParts {
    pub(crate) registry: Arc<RouteRegistry<CompiledRoute>>,
    pub(crate) dynamic_routes: Arc<HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>>,
    pub(crate) global_plugin_chain: PluginChain,
    pub(crate) static_sites: Arc<HashMap<String, Arc<StaticSiteRuntime>>>,
    pub(crate) route_lb_services: Arc<HashSet<String>>,
}

impl RouteSnapshot {
    /// 构造新的路由表子快照。
    pub(crate) fn new(parts: RouteSnapshotParts) -> Self {
        let RouteSnapshotParts {
            registry,
            dynamic_routes,
            global_plugin_chain,
            static_sites,
            route_lb_services,
        } = parts;
        Self {
            registry,
            dynamic_routes,
            global_plugin_chain,
            static_sites,
            route_lb_services,
        }
    }
}

/// 初始代际的子快照组合，仅供首次完整构建使用。
pub(crate) struct GenerationParts {
    pub(crate) routes: RouteSnapshot,
    pub(crate) policies: PolicySnapshot,
    pub(crate) tls_cert_manager: Arc<TlsCertificateManager>,
    pub(crate) acme_challenges: Arc<HashMap<String, String>>,
    pub(crate) mcp: Arc<McpGatewaySnapshot>,
    pub(crate) l4_snapshot: Arc<L4Snapshot>,
    pub(crate) grpc_transcode: Arc<GrpcTranscodeRegistry>,
    pub(crate) control_meta: Arc<ControlConfigSnapshot>,
}

/// 代际派生补丁：仅声明需要替换的子快照或字段，未声明维度由
/// [`GatewayGeneration::derive`] 统一从旧代际继承。
#[derive(Default)]
pub(crate) struct GenerationPatch {
    routes: Option<RouteSnapshot>,
    policies: Option<PolicySnapshot>,
    tls_cert_manager: Option<Arc<TlsCertificateManager>>,
    acme_challenges: Option<Arc<HashMap<String, String>>>,
    mcp: Option<Arc<McpGatewaySnapshot>>,
    l4_snapshot: Option<Arc<L4Snapshot>>,
    grpc_transcode: Option<Arc<GrpcTranscodeRegistry>>,
    control_meta: Option<Arc<ControlConfigSnapshot>>,
    applied_local_revision: Option<u64>,
}

impl GenerationPatch {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_routes(mut self, routes: RouteSnapshot) -> Self {
        self.routes = Some(routes);
        self
    }

    pub(crate) fn with_policies(mut self, policies: PolicySnapshot) -> Self {
        self.policies = Some(policies);
        self
    }

    pub(crate) fn with_tls_cert_manager(
        mut self,
        tls_cert_manager: Arc<TlsCertificateManager>,
    ) -> Self {
        self.tls_cert_manager = Some(tls_cert_manager);
        self
    }

    pub(crate) fn with_acme_challenges(
        mut self,
        acme_challenges: Arc<HashMap<String, String>>,
    ) -> Self {
        self.acme_challenges = Some(acme_challenges);
        self
    }

    pub(crate) fn with_mcp(mut self, mcp: Arc<McpGatewaySnapshot>) -> Self {
        self.mcp = Some(mcp);
        self
    }

    pub(crate) fn with_l4_snapshot(mut self, l4_snapshot: Arc<L4Snapshot>) -> Self {
        self.l4_snapshot = Some(l4_snapshot);
        self
    }

    pub(crate) fn with_grpc_transcode(
        mut self,
        grpc_transcode: Arc<GrpcTranscodeRegistry>,
    ) -> Self {
        self.grpc_transcode = Some(grpc_transcode);
        self
    }

    pub(crate) fn with_control_meta(mut self, control_meta: Arc<ControlConfigSnapshot>) -> Self {
        self.control_meta = Some(control_meta);
        self
    }

    pub(crate) fn with_applied_local_revision(mut self, revision: u64) -> Self {
        self.applied_local_revision = Some(revision);
        self
    }
}

/// 数据面代际快照：封装了路由表、策略、TLS、MCP、控制面元信息以及实例内本地修订号。
#[derive(Clone)]
pub(crate) struct GatewayGeneration {
    generation_id: u64,
    runtime: Arc<GatewayGenerationRuntime>,
    routes: RouteSnapshot,
    policies: PolicySnapshot,
    tls_cert_manager: Arc<TlsCertificateManager>,
    acme_challenges: Arc<HashMap<String, String>>,
    mcp: Arc<McpGatewaySnapshot>,
    l4_snapshot: Arc<L4Snapshot>,
    grpc_transcode: Arc<GrpcTranscodeRegistry>,
    control_meta: Arc<ControlConfigSnapshot>,
    applied_local_revision: u64,
}

impl GatewayGeneration {
    /// 构造首个运行代际（代际编号固定为 1，本地修订号为 0）。
    pub(crate) fn initial(runtime: Arc<GatewayGenerationRuntime>, parts: GenerationParts) -> Self {
        Self {
            generation_id: 1,
            runtime,
            routes: parts.routes,
            policies: parts.policies,
            tls_cert_manager: parts.tls_cert_manager,
            acme_challenges: parts.acme_challenges,
            mcp: parts.mcp,
            l4_snapshot: parts.l4_snapshot,
            grpc_transcode: parts.grpc_transcode,
            control_meta: parts.control_meta,
            applied_local_revision: 0,
        }
    }

    /// 基于当前代际与补丁派生下一代快照。
    pub(crate) fn derive(&self, patch: GenerationPatch) -> Self {
        Self {
            generation_id: self.generation_id.saturating_add(1),
            runtime: Arc::clone(&self.runtime),
            routes: patch.routes.unwrap_or_else(|| self.routes.clone()),
            policies: patch.policies.unwrap_or_else(|| self.policies.clone()),
            tls_cert_manager: patch
                .tls_cert_manager
                .unwrap_or_else(|| Arc::clone(&self.tls_cert_manager)),
            acme_challenges: patch
                .acme_challenges
                .unwrap_or_else(|| Arc::clone(&self.acme_challenges)),
            mcp: patch.mcp.unwrap_or_else(|| Arc::clone(&self.mcp)),
            l4_snapshot: patch
                .l4_snapshot
                .unwrap_or_else(|| Arc::clone(&self.l4_snapshot)),
            grpc_transcode: patch
                .grpc_transcode
                .unwrap_or_else(|| Arc::clone(&self.grpc_transcode)),
            control_meta: patch
                .control_meta
                .unwrap_or_else(|| Arc::clone(&self.control_meta)),
            applied_local_revision: patch
                .applied_local_revision
                .unwrap_or(self.applied_local_revision),
        }
    }

    #[inline]
    pub(crate) fn generation_id(&self) -> u64 {
        self.generation_id
    }

    #[inline]
    pub(crate) fn runtime(&self) -> &GatewayGenerationRuntime {
        &self.runtime
    }

    #[inline]
    pub(crate) fn route_registry(&self) -> &Arc<RouteRegistry<CompiledRoute>> {
        &self.routes.registry
    }

    pub(crate) fn route_lb_services(&self) -> &Arc<HashSet<String>> {
        &self.routes.route_lb_services
    }

    #[inline]
    pub(crate) fn dynamic_routes(
        &self,
    ) -> &Arc<HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>> {
        &self.routes.dynamic_routes
    }

    #[inline]
    pub(crate) fn global_plugin_chain(&self) -> &PluginChain {
        &self.routes.global_plugin_chain
    }

    #[inline]
    pub(crate) fn static_sites(&self) -> &Arc<HashMap<String, Arc<StaticSiteRuntime>>> {
        &self.routes.static_sites
    }

    #[inline]
    pub(crate) fn policy_slots(&self) -> &Arc<PolicySlotTable> {
        &self.policies.slots
    }

    #[inline]
    pub(crate) fn service_policies(&self) -> &Arc<[ServiceRuntimePolicy]> {
        &self.policies.service_policies
    }

    #[inline]
    pub(crate) fn route_timeout_policies(&self) -> &Arc<[ProtocolPeerPolicies]> {
        &self.policies.route_timeout_policies
    }

    #[inline]
    pub(crate) fn default_peer_policies(&self) -> &DefaultPeerPolicies {
        &self.policies.default_peer_policies
    }

    #[inline]
    pub(crate) fn global_timeouts(&self) -> &GlobalTimeouts {
        &self.policies.global_timeouts
    }

    #[inline]
    pub(crate) fn tls_cert_manager(&self) -> &Arc<TlsCertificateManager> {
        &self.tls_cert_manager
    }

    #[inline]
    pub(crate) fn acme_challenges(&self) -> &Arc<HashMap<String, String>> {
        &self.acme_challenges
    }

    #[inline]
    pub(crate) fn mcp(&self) -> &Arc<McpGatewaySnapshot> {
        &self.mcp
    }

    #[inline]
    pub(crate) fn l4_snapshot(&self) -> &Arc<L4Snapshot> {
        &self.l4_snapshot
    }

    #[inline]
    pub(crate) fn grpc_transcode(&self) -> &Arc<GrpcTranscodeRegistry> {
        &self.grpc_transcode
    }

    #[inline]
    pub(crate) fn control_meta(&self) -> &Arc<ControlConfigSnapshot> {
        &self.control_meta
    }

    #[inline]
    pub(crate) fn applied_local_revision(&self) -> u64 {
        self.applied_local_revision
    }

    #[inline]
    pub(crate) fn service_policy_by_slot(
        &self,
        slot: ServiceSlot,
    ) -> Option<&ServiceRuntimePolicy> {
        self.policies.service_policies.get(slot.index())
    }

    #[inline]
    pub(crate) fn route_timeout_policy_by_slot(
        &self,
        slot: RouteTimeoutSlot,
    ) -> Option<&ProtocolPeerPolicies> {
        self.policies.route_timeout_policies.get(slot.index())
    }

    pub(crate) fn service_policy_by_name(&self, name: &str) -> Option<&ServiceRuntimePolicy> {
        let slot = self.policies.slots.service_slot(name)?;
        self.service_policy_by_slot(slot)
    }
}
