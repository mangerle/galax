//! 网关运行代际快照与编译期不可变数据契约。
//!
//! 将数据面请求路径消费的不可变代际结构（[`GatewayGeneration`]、[`CompiledRoute`] 等）
//! 与控制面编排入口（[`super::Gateway`]、[`super::ControlPlane`]）分离，避免引擎顶层模块职责混杂。

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;

use galax_discovery::CompositeDiscoveryClient;
use galax_lb::{LoadBalancerRegistry, ServiceLoadBalancer};
use galax_mcp::{McpGatewaySnapshot, SessionRegistry};
use galax_model::{
    DiscoveryConfig, LbPolicy, McpServiceConfig, PluginDefinition, RuntimeConfig, ServiceConfig,
    ServiceName, TimeoutConfig, UpstreamProtocol, UpstreamTarget,
};
use galax_router::{RouteEntry, RouteRegistry};

use super::builder::{PluginChain, PluginInstanceCache, PolicySlotTable};
use crate::metrics::RouteMetricCache;
use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};
use crate::tls::TlsCertificateManager;

/// MCP 路由的统一 id: 所有 `mcp_services` 共享一条 catch-all 路由。
pub(crate) const MCP_ROUTE_ID: &str = "__mcp_servers__";

/// 编译期预解析的直连目标，消除热路径 IPv6/端口解析与 `format!("{domain}:{port}")` 分配。
#[derive(Clone)]
pub enum CompiledDirectTarget {
    SocketAddr(SocketAddr),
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
    pub metrics: RouteMetricCache,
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
    pub(crate) fn for_target(target: &UpstreamTarget) -> Self {
        match target {
            UpstreamTarget::Mcp => Self::Mcp,
            _ => Self::Http,
        }
    }
}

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
    /// 本代际不可变的服务与自定义路由超时槽位表（随代际原子发布，无锁查询且天然支持编译失败回滚）。
    pub(crate) policy_slots: Arc<PolicySlotTable>,
    pub(crate) route_registry: Arc<RouteRegistry<CompiledRoute>>,
    /// 自动发现衍生的兜底路由（`service_name -> 编译期路由条目`），与显式路由树分离，服务上下线不触发主路由树重建
    pub(crate) dynamic_routes: Arc<HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>>,
    /// 按永久 `service_slot` 连续切片索引的编译期运行时策略（LB 绑定与三协议预计算超时），与路由树正交解耦
    pub(crate) service_policies: Arc<[ServiceRuntimePolicy]>,
    /// 按永久 `timeout_slot` 连续切片索引的路由级覆盖超时预合并策略
    pub(crate) route_timeout_policies: Arc<[ProtocolPeerPolicies]>,
    /// 全局默认三协议 Peer 策略快照
    pub(crate) default_peer_policies: DefaultPeerPolicies,
    /// 仅含全局插件的预编译流水线，供自动发现兜底路由共享
    pub(crate) global_plugin_chain: PluginChain,
    pub(crate) tls_cert_manager: Arc<TlsCertificateManager>,
    /// MCP 注册表、自定义路径、统一前缀与 SSE 模式的单一不可变快照。
    pub(crate) mcp: Arc<McpGatewaySnapshot>,
    /// 与当前路由快照同版本的轻量化控制面元信息（不含全量 `routes` 列表）。
    pub(crate) control_meta: Arc<ControlConfigSnapshot>,
    /// 与当前路由快照同版本的全局超时基线。
    pub(crate) global_timeouts: GlobalTimeouts,
    /// 当前运行快照已应用的实例内本地修订号；0 表示尚未消费带序号的外部事件。
    pub(crate) applied_local_revision: u64,
}

impl GatewayGeneration {
    /// 按 `CompiledRoute.service_slot` 执行 O(1) 无锁切片查找服务运行时策略。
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
        let slot = self.policy_slots.service_slot(name)?;
        self.service_policy_by_slot(slot)
    }
}
