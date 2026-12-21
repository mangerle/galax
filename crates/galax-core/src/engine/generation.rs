//! 网关运行代际快照与编译期不可变数据契约。
//!
//! 将数据面请求路径消费的不可变代际结构（[`GatewayGeneration`]、[`CompiledRoute`] 等）
//! 与控制面编排入口（[`super::Gateway`]、[`super::coordinator::ControlPlaneCoordinator`]）分离，避免引擎顶层模块职责混杂。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use galax_discovery::CompositeDiscoveryClient;
use galax_grpc_transcode::{CompiledTranscodeBinding, GrpcTranscodeRegistry};
use galax_lb::{LoadBalancerRegistry, ServiceLoadBalancer};
use galax_mcp::{McpGatewaySnapshot, SessionRegistry};
use galax_model::{
    DiscoveryConfig, LbPolicy, McpServiceConfig, PluginDefinition, RuntimeConfig, ServiceConfig,
    ServiceName, StaticSiteConfig, TimeoutConfig, UpstreamProtocol, UpstreamTarget,
};
use galax_router::{RouteEntry, RouteRegistry};

use super::builder::{PluginChain, PluginInstanceCache, PolicySlotTable};
use crate::l4::L4Snapshot;
use crate::metrics::RouteMetricCache;
use crate::proxy::retry::CompiledRetryPolicy;
use crate::proxy::timeout::{GlobalTimeouts, PrecomputedPeerPolicy};
use crate::static_site::StaticSiteRuntime;
use crate::tls::TlsCertificateManager;

/// MCP 路由的统一 id: 所有 `mcp_services` 共享一条 catch-all 路由。
pub(crate) const MCP_ROUTE_ID: &str = "__mcp_servers__";
/// gRPC 自动转码合成路由 ID 前缀（展开为主路由树一等条目，共享插件链、槽位与指标）。
pub(crate) const GRPC_ROUTE_ID_PREFIX: &str = "__grpc__:";

/// 编译期预解析的直连目标，消除热路径 IPv6/端口解析与 `format!("{domain}:{port}")` 分配。
#[derive(Clone)]
pub enum CompiledDirectTarget {
    SocketAddr {
        addr: SocketAddr,
        /// TLS 握手所需的 SNI 文本（IP 字面量字符串化），编译期预格式化避免每请求重复格式化。
        tls_sni: Arc<str>,
    },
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
///
/// # 设计原理（Why）
/// 首次请求触发 LB 懒加载时，当前代际快照已经发布，无法直接改写 [`CompiledLbBinding`]；
/// 将 LB 句柄放入该代际绑定的 `OnceLock` 单元后，慢路径解析结果可原地写回，
/// 后续请求直接 `OnceLock::get()` 零原子写借用，避免每次请求都进入注册表异步查找路径。
/// 每代策略重建时按注册表当前就绪实例重新播种新单元，防止代际复用陈旧或已回收的 LB 引用。
///
/// # 代价与局限（Trade-offs）
/// `OnceLock` 仅支持单次写入：若某服务的发现 watch 在当前代际存活期间异常关闭并由注册表
/// 重建新 LB，当前代际内无法覆盖已写入的旧 `OnceLock`，该服务会先安全退化到慢路径
/// （查注册表获取新 LB）直到下一次代际重建重新播种；以此换取热路径 `active_lb()` 直接
/// 返回零守卫 `&ServiceLoadBalancer` 引用。
#[derive(Clone)]
pub struct CompiledLbBinding {
    pub(crate) lb: Arc<OnceLock<Arc<ServiceLoadBalancer>>>,
    pub policy: LbPolicy,
}

impl CompiledLbBinding {
    /// 按代际固定策略创建绑定单元，并用当前注册表已就绪的 LB 预填充（若存在）。
    pub(crate) fn new(policy: LbPolicy, prebound: Option<Arc<ServiceLoadBalancer>>) -> Self {
        let cell = OnceLock::new();
        if let Some(lb) = prebound {
            let _ = cell.set(lb);
        }
        Self {
            lb: Arc::new(cell),
            policy,
        }
    }

    /// 读取已绑定的 LB（未初始化或已关闭时由调用方走慢路径处理）。
    #[inline]
    pub(crate) fn prebound(&self) -> Option<&Arc<ServiceLoadBalancer>> {
        self.lb.get()
    }

    /// 将懒加载得到的 LB 写入共享绑定单元；并发首请求仅保留首个写入结果。
    #[inline]
    pub(crate) fn bind(&self, lb: Arc<ServiceLoadBalancer>) {
        let _ = self.lb.get_or_init(|| lb);
    }
}

/// 静态资源路由在编译期固化的执行目标。
///
/// 仅持有轻量的站点 ID 与 `alias` 挂载前缀裁剪段数，运行期从同代际
/// [`GatewayGeneration::static_sites`] 中查询 [`StaticSiteRuntime`]：
/// 既保持同一代际视图一致，又解除路由树对站点运行态的强绑定，使静态站点配置
/// 热更新时可直接复用现有路由注册表而无需全量重建万级路由树。
#[derive(Clone)]
pub struct CompiledStaticTarget {
    /// 静态站点唯一标识（复用站点运行视图的 `Arc<str>` 零拷贝切片）。
    pub(crate) site_id: Arc<str>,
    /// `alias` 语义下裁剪路径前缀段数；`root` 语义为 `None`。
    pub(crate) alias_segments: Option<usize>,
}

/// 强类型服务运行时策略槽位句柄（编译期隔离于 [`RouteTimeoutSlot`]，杜绝裸 `u32` 错槽传参）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ServiceSlot(u32);

impl ServiceSlot {
    #[inline]
    pub(crate) const fn new(index: u32) -> Self {
        Self(index)
    }

    #[inline]
    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

/// 强类型路由级预合并超时槽位句柄（编译期隔离于 [`ServiceSlot`]，杜绝裸 `u32` 错槽传参）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RouteTimeoutSlot(u32);

impl RouteTimeoutSlot {
    #[inline]
    pub(crate) const fn new(index: u32) -> Self {
        Self(index)
    }

    #[inline]
    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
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
    /// `LoadBalance` 目标在 [`PolicySnapshot::service_policies`] 中的强类型槽位句柄，
    /// 热路径通过 O(1) 切片索引直取，彻底消除每请求 `HashMap<String, _>` 查表与裸 `u32` 错槽风险。
    pub service_slot: Option<ServiceSlot>,
    /// 显式配置了 `route.timeout` 的路由在 [`PolicySnapshot::route_timeout_policies`]
    /// 中的强类型预合并超时槽位句柄，避免在数据面现场重算四级超时。
    pub timeout_slot: Option<RouteTimeoutSlot>,
    /// 显式配置了 `route.retry` 的路由级编译重试策略；未配置时回落服务级或默认策略。
    pub(crate) retry_policy: Option<CompiledRetryPolicy>,
    /// `static://` 路由编译期目标；非静态路由为 `None`。
    pub(crate) static_target: Option<CompiledStaticTarget>,
    /// gRPC 自动转码预编译绑定载荷（编译期直接嵌入主路由节点，数据面单次匹配直取）。
    pub(crate) grpc_binding: Option<CompiledTranscodeBinding>,
    pub metrics: RouteMetricCache,
    /// 路由定义规范化指纹（含 uri/order/predicates/plugins/strip/static_mount/timeout），
    /// 供增量重建 O(1) 判定路由是否变化，避免逐字段深比较 HashMap 与 JSON 参数。
    pub(crate) definition_fingerprint: u64,
}

/// 预编译的上游 TLS / mTLS 凭据（在配置加载期解析 PEM，热路径仅做 `Arc::clone` 零 I/O）。
#[derive(Clone)]
pub(crate) struct CompiledUpstreamTls {
    pub(crate) client_cert_key: Option<Arc<pingora::utils::tls::CertKey>>,
    pub(crate) ca: Option<Arc<pingora::protocols::tls::CaType>>,
    pub(crate) verify_cert: bool,
    pub(crate) verify_hostname: bool,
}

impl CompiledUpstreamTls {
    /// 从 [`galax_model::UpstreamTlsConfig`] 读取并预解析上游 mTLS 客户端证书与自定义 CA。
    pub(crate) fn from_config(
        service_name: &str,
        cfg: &galax_model::UpstreamTlsConfig,
    ) -> anyhow::Result<Self> {
        let client_cert_key = match (&cfg.client_cert, &cfg.client_key) {
            (Some(cert_path), Some(key_path)) => {
                let cert_pem = std::fs::read(cert_path).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 读取上游 mTLS 客户端证书失败 ({cert_path}): {err}"
                    )
                })?;
                let key_pem = std::fs::read(key_path).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 读取上游 mTLS 客户端私钥失败 ({key_path}): {err}"
                    )
                })?;
                let certs = pingora::tls::x509::X509::stack_from_pem(&cert_pem).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 解析上游 mTLS 客户端证书 PEM 失败 ({cert_path}): {err}"
                    )
                })?;
                let key =
                    pingora::tls::pkey::PKey::private_key_from_pem(&key_pem).map_err(|err| {
                        anyhow::anyhow!(
                            "服务 [{service_name}] 解析上游 mTLS 客户端私钥 PEM 失败 ({key_path}): {err}"
                        )
                    })?;
                Some(Arc::new(pingora::utils::tls::CertKey::new(certs, key)))
            }
            _ => None,
        };

        let ca = match &cfg.ca_cert {
            Some(ca_path) => {
                let ca_pem = std::fs::read(ca_path).map_err(|err| {
                    anyhow::anyhow!("服务 [{service_name}] 读取上游 CA 证书失败 ({ca_path}): {err}")
                })?;
                let certs = pingora::tls::x509::X509::stack_from_pem(&ca_pem).map_err(|err| {
                    anyhow::anyhow!(
                        "服务 [{service_name}] 解析上游 CA 证书 PEM 失败 ({ca_path}): {err}"
                    )
                })?;
                Some(Arc::new(certs.into_boxed_slice()))
            }
            None => None,
        };

        Ok(Self {
            client_cert_key,
            ca,
            verify_cert: cfg.verify_cert,
            verify_hostname: cfg.verify_hostname,
        })
    }

    /// 将预编译的上游 TLS / mTLS 策略应用到 Pingora [`HttpPeer`]。
    pub(crate) fn apply_to(&self, peer: &mut pingora::upstreams::peer::HttpPeer) {
        peer.options.verify_cert = self.verify_cert;
        peer.options.verify_hostname = self.verify_hostname;
        if let Some(ref cert_key) = self.client_cert_key {
            peer.client_cert_key = Some(Arc::clone(cert_key));
        }
        if let Some(ref ca) = self.ca {
            peer.options.ca = Some(Arc::clone(ca));
        }
    }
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
    pub(crate) retry_policy: Option<CompiledRetryPolicy>,
    pub(crate) upstream_tls: Option<CompiledUpstreamTls>,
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
    Static,
    GrpcTranscode,
}

impl RouteExecutor {
    /// 根据路由目标与显式 gRPC 转码绑定载荷固化协议执行器（不再依赖字符串前缀隐式判定）。
    pub(crate) fn for_route(target: &UpstreamTarget, has_grpc_binding: bool) -> Self {
        if has_grpc_binding {
            return Self::GrpcTranscode;
        }
        Self::for_target(target)
    }

    /// 根据路由目标固化协议执行器。
    pub(crate) fn for_target(target: &UpstreamTarget) -> Self {
        match target {
            UpstreamTarget::Mcp => Self::Mcp,
            UpstreamTarget::Static { .. } => Self::Static,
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
    ///
    /// 各字段独立包装为 `Arc`，新代际未变更维度直接共享指针；路由或静态站点等
    /// 未涉及控制面元数据的变更不再重复克隆 services/MCP/发现源等大对象。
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
///
/// # 设计原理（Why）
/// 三者由控制面同批编译并随同一代际发布，收敛为独立值类型后，`GatewayGeneration`
/// 只负责组合子快照；热更新路径通过 [`GenerationPatch`] 声明替换维度，未声明维度由
/// [`GatewayGeneration::derive`] 统一继承，避免新增代际字段时在多个手写构造点遗漏。
#[derive(Clone)]
pub(crate) struct RouteSnapshot {
    pub(crate) registry: Arc<RouteRegistry<CompiledRoute>>,
    /// 自动发现衍生的兜底路由（`service_name -> 编译期路由条目`），与显式路由树分离，服务上下线不触发主路由树重建
    pub(crate) dynamic_routes: Arc<HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>>,
    /// 仅含全局插件的预编译流水线，供自动发现兜底路由共享
    pub(crate) global_plugin_chain: PluginChain,
    /// 本代际编译期固化的静态站点运行视图；无静态站点变更时跨代际复用同一 `Arc`。
    pub(crate) static_sites: Arc<HashMap<String, Arc<StaticSiteRuntime>>>,
    /// 显式路由引用的 LB 服务名索引，随路由注册表构建/更新预计算，供提交期 LB 回收 O(1) 判断，
    /// 避免每次代际提交（含超时热更新与发现变更）遍历全量显式路由。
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
    ///
    /// # 设计原理（Why）
    /// 槽位索引（`CompiledRoute.service_slot` / `timeout_slot`）在路由编译期写入路由条目，
    /// 必须与同代际 [`PolicySnapshot`] 的槽位表严格对齐；子快照值类型保证调用方始终
    /// 成组替换路由表与策略，避免只更新其中一半导致索引错位。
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

/// 策略子快照：服务槽位表、服务运行时策略切片、路由级超时策略与全局超时基线。
///
/// # 不变式（Invariants）
/// - `service_policies.len() == slots.service_count()`
/// - `route_timeout_policies.len() == slots.route_timeout_count()`
/// - `route_timeout_policies` 已基于 `slots`、`service_policies` 与 `global_timeouts` 预合并
///
/// 构造器通过 `debug_assert!` 在调试构建期捕获槽位与切片错位，生产路径保持零开销。
#[derive(Clone)]
pub(crate) struct PolicySnapshot {
    /// 本代际不可变的服务与自定义路由超时槽位表（随代际原子发布，无锁查询且天然支持编译失败回滚）。
    pub(crate) slots: Arc<PolicySlotTable>,
    /// 按永久 `service_slot` 连续切片索引的编译期运行时策略（LB 绑定与三协议预计算超时），与路由树正交解耦
    pub(crate) service_policies: Arc<[ServiceRuntimePolicy]>,
    /// 按永久 `timeout_slot` 连续切片索引的路由级覆盖超时预合并策略
    pub(crate) route_timeout_policies: Arc<[ProtocolPeerPolicies]>,
    /// 全局默认三协议 Peer 策略快照
    pub(crate) default_peer_policies: DefaultPeerPolicies,
    /// 与当前路由快照同版本的全局超时基线
    pub(crate) global_timeouts: GlobalTimeouts,
}

impl PolicySnapshot {
    /// 构造策略子快照并校验槽位与策略切片长度对齐。
    pub(crate) fn new(
        slots: Arc<PolicySlotTable>,
        service_policies: Arc<[ServiceRuntimePolicy]>,
        route_timeout_policies: Arc<[ProtocolPeerPolicies]>,
        default_peer_policies: DefaultPeerPolicies,
        global_timeouts: GlobalTimeouts,
    ) -> Self {
        debug_assert_eq!(
            slots.service_count(),
            service_policies.len(),
            "服务槽位总数必须与服务策略切片长度一致"
        );
        debug_assert_eq!(
            slots.route_timeout_count(),
            route_timeout_policies.len(),
            "路由超时槽位总数必须与预合并超时策略切片长度一致"
        );
        Self {
            slots,
            service_policies,
            route_timeout_policies,
            default_peer_policies,
            global_timeouts,
        }
    }
}

/// 初始代际的子快照组合，仅供首次完整构建使用。
pub(crate) struct GenerationParts {
    pub(crate) routes: RouteSnapshot,
    pub(crate) policies: PolicySnapshot,
    pub(crate) tls_cert_manager: Arc<TlsCertificateManager>,
    pub(crate) mcp: Arc<McpGatewaySnapshot>,
    pub(crate) l4_snapshot: Arc<L4Snapshot>,
    pub(crate) grpc_transcode: Arc<GrpcTranscodeRegistry>,
    pub(crate) control_meta: Arc<ControlConfigSnapshot>,
}

/// 代际派生补丁：仅声明需要替换的子快照或字段，未声明维度由
/// [`GatewayGeneration::derive`] 统一从旧代际继承。
///
/// # 设计原理（Why）
/// 全量重建、选择性重建、超时基线更新、发现路由重建、MCP 工具刷新与修订号推进
/// 共享同一补丁协议：`generation_id` 递增与未变维度的继承收敛到 `derive` 唯一实现，
/// 新增代际维度只需扩展本类型，避免多处手写构造点字段漂移。
#[derive(Default)]
pub(crate) struct GenerationPatch {
    routes: Option<RouteSnapshot>,
    policies: Option<PolicySnapshot>,
    tls_cert_manager: Option<Arc<TlsCertificateManager>>,
    mcp: Option<Arc<McpGatewaySnapshot>>,
    l4_snapshot: Option<Arc<L4Snapshot>>,
    grpc_transcode: Option<Arc<GrpcTranscodeRegistry>>,
    control_meta: Option<Arc<ControlConfigSnapshot>>,
    applied_local_revision: Option<u64>,
}

impl GenerationPatch {
    /// 创建空补丁（所有维度继承旧代际）。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 替换路由表子快照。
    pub(crate) fn with_routes(mut self, routes: RouteSnapshot) -> Self {
        self.routes = Some(routes);
        self
    }

    /// 替换策略子快照。
    pub(crate) fn with_policies(mut self, policies: PolicySnapshot) -> Self {
        self.policies = Some(policies);
        self
    }

    /// 替换 TLS 证书管理器。
    pub(crate) fn with_tls_cert_manager(
        mut self,
        tls_cert_manager: Arc<TlsCertificateManager>,
    ) -> Self {
        self.tls_cert_manager = Some(tls_cert_manager);
        self
    }

    /// 替换 MCP 运行快照。
    pub(crate) fn with_mcp(mut self, mcp: Arc<McpGatewaySnapshot>) -> Self {
        self.mcp = Some(mcp);
        self
    }

    /// 替换原生 L4 透传路由快照。
    pub(crate) fn with_l4_snapshot(mut self, l4_snapshot: Arc<L4Snapshot>) -> Self {
        self.l4_snapshot = Some(l4_snapshot);
        self
    }

    /// 替换 HTTP/JSON ↔ gRPC 自动转码注册表快照。
    pub(crate) fn with_grpc_transcode(
        mut self,
        grpc_transcode: Arc<GrpcTranscodeRegistry>,
    ) -> Self {
        self.grpc_transcode = Some(grpc_transcode);
        self
    }

    /// 替换控制面元信息快照。
    pub(crate) fn with_control_meta(mut self, control_meta: Arc<ControlConfigSnapshot>) -> Self {
        self.control_meta = Some(control_meta);
        self
    }

    /// 设置随本次提交生效的实例内本地修订号。
    pub(crate) fn with_applied_local_revision(mut self, revision: u64) -> Self {
        self.applied_local_revision = Some(revision);
        self
    }
}

/// 数据面代际快照：封装了路由表、策略、TLS、MCP、控制面元信息以及实例内本地修订号。
///
/// 请求一次 load 后固定使用同代际组件，避免热更新撕裂窗口。字段保持私有并通过
/// 只读访问方法暴露，使“代际只能经 [`GatewayGeneration::initial`] 首次构造或经
/// [`GatewayGeneration::derive`] 派生”成为类型层面可依赖的不变式。
#[derive(Clone)]
pub(crate) struct GatewayGeneration {
    /// 当前数据面代际编号，仅用于观测和测试，不参与配置回滚。
    generation_id: u64,
    /// 本代际共享的 LB、发现、插件缓存与 MCP 会话组件。
    runtime: Arc<GatewayGenerationRuntime>,
    routes: RouteSnapshot,
    policies: PolicySnapshot,
    tls_cert_manager: Arc<TlsCertificateManager>,
    /// MCP 注册表、自定义路径、统一前缀与 SSE 模式的单一不可变快照。
    mcp: Arc<McpGatewaySnapshot>,
    /// 原生 L4 TCP / TLS SNI 透传路由快照（与 L7 路由同代际原子发布）。
    l4_snapshot: Arc<L4Snapshot>,
    /// HTTP/JSON ↔ gRPC 自动转码注册表快照（与 L7 路由同代际原子发布）。
    grpc_transcode: Arc<GrpcTranscodeRegistry>,
    /// 与当前路由快照同版本的轻量化控制面元信息（不含全量 `routes` 列表）。
    control_meta: Arc<ControlConfigSnapshot>,
    /// 当前运行快照已应用的实例内本地修订号；0 表示尚未消费带序号的外部事件。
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
            mcp: parts.mcp,
            l4_snapshot: parts.l4_snapshot,
            grpc_transcode: parts.grpc_transcode,
            control_meta: parts.control_meta,
            applied_local_revision: 0,
        }
    }

    /// 基于当前代际与补丁派生下一代快照。
    ///
    /// # 设计原理（Why）
    /// 未在补丁中声明的维度统一克隆旧代际的共享句柄（`Arc` 浅拷贝），既保证同代际
    /// 组件一致性，又避免热更新路径手写十余个字段的复制逻辑；代际编号仅在此处统一
    /// 递增，杜绝多处 `saturating_add(1)` 遗漏或重复。
    pub(crate) fn derive(&self, patch: GenerationPatch) -> Self {
        Self {
            generation_id: self.generation_id.saturating_add(1),
            runtime: Arc::clone(&self.runtime),
            routes: patch.routes.unwrap_or_else(|| self.routes.clone()),
            policies: patch.policies.unwrap_or_else(|| self.policies.clone()),
            tls_cert_manager: patch
                .tls_cert_manager
                .unwrap_or_else(|| Arc::clone(&self.tls_cert_manager)),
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

    /// 当前数据面代际编号（用于发布状态、日志与测试观测）。
    #[inline]
    pub(crate) fn generation_id(&self) -> u64 {
        self.generation_id
    }

    /// 跨代际共享的运行时组件。
    #[inline]
    pub(crate) fn runtime(&self) -> &GatewayGenerationRuntime {
        &self.runtime
    }

    /// 路由表子快照中的显式路由注册表。
    #[inline]
    pub(crate) fn route_registry(&self) -> &Arc<RouteRegistry<CompiledRoute>> {
        &self.routes.registry
    }

    /// 返回显式路由引用服务名索引。
    pub(crate) fn route_lb_services(&self) -> &Arc<HashSet<String>> {
        &self.routes.route_lb_services
    }

    /// 路由表子快照中的自动发现兜底路由映射。
    #[inline]
    pub(crate) fn dynamic_routes(
        &self,
    ) -> &Arc<HashMap<ServiceName, Arc<RouteEntry<CompiledRoute>>>> {
        &self.routes.dynamic_routes
    }

    /// 路由表子快照中的全局插件流水线。
    #[inline]
    pub(crate) fn global_plugin_chain(&self) -> &PluginChain {
        &self.routes.global_plugin_chain
    }

    /// 路由表子快照中的静态站点运行视图映射。
    #[inline]
    pub(crate) fn static_sites(&self) -> &Arc<HashMap<String, Arc<StaticSiteRuntime>>> {
        &self.routes.static_sites
    }

    /// 策略子快照中的槽位表。
    #[inline]
    pub(crate) fn policy_slots(&self) -> &Arc<PolicySlotTable> {
        &self.policies.slots
    }

    /// 策略子快照中的服务运行时策略切片。
    #[inline]
    pub(crate) fn service_policies(&self) -> &Arc<[ServiceRuntimePolicy]> {
        &self.policies.service_policies
    }

    /// 策略子快照中的路由级预合并超时策略切片。
    #[inline]
    pub(crate) fn route_timeout_policies(&self) -> &Arc<[ProtocolPeerPolicies]> {
        &self.policies.route_timeout_policies
    }

    /// 策略子快照中的全局默认 Peer 策略。
    #[inline]
    pub(crate) fn default_peer_policies(&self) -> &DefaultPeerPolicies {
        &self.policies.default_peer_policies
    }

    /// 策略子快照中的全局超时基线。
    #[inline]
    pub(crate) fn global_timeouts(&self) -> &GlobalTimeouts {
        &self.policies.global_timeouts
    }

    /// 当前代际的 TLS 证书管理器。
    #[inline]
    pub(crate) fn tls_cert_manager(&self) -> &Arc<TlsCertificateManager> {
        &self.tls_cert_manager
    }

    /// 当前代际的 MCP 运行快照。
    #[inline]
    pub(crate) fn mcp(&self) -> &Arc<McpGatewaySnapshot> {
        &self.mcp
    }

    /// 当前代际的原生 L4 透传路由快照。
    #[inline]
    pub(crate) fn l4_snapshot(&self) -> &Arc<L4Snapshot> {
        &self.l4_snapshot
    }

    /// 当前代际的 HTTP/JSON ↔ gRPC 自动转码注册表快照。
    #[inline]
    pub(crate) fn grpc_transcode(&self) -> &Arc<GrpcTranscodeRegistry> {
        &self.grpc_transcode
    }

    /// 当前代际的轻量化控制面元信息快照。
    #[inline]
    pub(crate) fn control_meta(&self) -> &Arc<ControlConfigSnapshot> {
        &self.control_meta
    }

    /// 当前运行快照已应用的实例内本地修订号。
    #[inline]
    pub(crate) fn applied_local_revision(&self) -> u64 {
        self.applied_local_revision
    }

    /// 按 `CompiledRoute.service_slot` 执行 O(1) 无锁切片查找服务运行时策略。
    #[inline]
    pub(crate) fn service_policy_by_slot(
        &self,
        slot: ServiceSlot,
    ) -> Option<&ServiceRuntimePolicy> {
        self.policies.service_policies.get(slot.index())
    }

    /// 按 `CompiledRoute.timeout_slot` 执行 O(1) 无锁切片查找路由级预合并超时策略。
    #[inline]
    pub(crate) fn route_timeout_policy_by_slot(
        &self,
        slot: RouteTimeoutSlot,
    ) -> Option<&ProtocolPeerPolicies> {
        self.policies.route_timeout_policies.get(slot.index())
    }

    /// 按服务名查找当前代际服务策略（供 MCP 动态选点及控制面/测试检查复用）。
    pub(crate) fn service_policy_by_name(&self, name: &str) -> Option<&ServiceRuntimePolicy> {
        let slot = self.policies.slots.service_slot(name)?;
        self.service_policy_by_slot(slot)
    }
}
