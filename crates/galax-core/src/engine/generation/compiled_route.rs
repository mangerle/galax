//! 路由编译期目标与执行载荷契约（非法状态不可表示）。

use std::net::SocketAddr;
use std::sync::Arc;

use galax_grpc_transcode::CompiledTranscodeBinding;
use galax_model::UpstreamProtocol;

use super::policy::{RouteTimeoutSlot, ServiceSlot};
use crate::engine::builder::PluginChain;
use crate::metrics::RouteMetricCache;
use crate::proxy::retry::CompiledRetryPolicy;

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

/// 静态资源路由在编译期固化的执行目标。
///
/// 仅持有轻量的站点 ID 与 `alias` 挂载前缀裁剪段数，运行期从同代际
/// [`super::GatewayGeneration::static_sites`] 中查询 `StaticSiteRuntime`：
/// 既保持同一代际视图一致，又解除路由树对站点运行态的强绑定，使静态站点配置
/// 热更新时可直接复用现有路由注册表而无需全量重建万级路由树。
#[derive(Clone)]
pub struct CompiledStaticTarget {
    /// 静态站点唯一标识（复用站点运行视图的 `Arc<str>` 零拷贝切片）。
    pub(crate) site_id: Arc<str>,
    /// `alias` 语义下裁剪路径前缀段数；`root` 语义为 `None`。
    pub(crate) alias_segments: Option<usize>,
}

/// 编译期固化的网络上游目标（由 HTTP 代理与 gRPC 转码共享，消除并列 `Option`）。
#[derive(Clone)]
pub enum CompiledUpstream {
    /// 服务发现负载均衡目标（`lb://` / `lbs://`）
    LoadBalance {
        /// 热路径 O(1) 服务运行时策略槽位（无槽位表时为 `None`）
        service_slot: Option<ServiceSlot>,
        is_tls: bool,
        protocol: UpstreamProtocol,
    },
    /// 直连目标（`http://` / `https://` / `ws://` / `wss://` / `h2c://` / `h2://`）
    Direct {
        target: CompiledDirectTarget,
        is_tls: bool,
        protocol: UpstreamProtocol,
    },
}

impl CompiledUpstream {
    /// 返回关联的服务策略槽位（仅 `LoadBalance` 变体有值）。
    #[inline]
    pub const fn service_slot(&self) -> Option<ServiceSlot> {
        match self {
            Self::LoadBalance { service_slot, .. } => *service_slot,
            Self::Direct { .. } => None,
        }
    }

    /// 返回编译期预解析的直连目标（仅 `Direct` 变体有值）。
    #[inline]
    pub const fn direct_target(&self) -> Option<&CompiledDirectTarget> {
        match self {
            Self::Direct { target, .. } => Some(target),
            Self::LoadBalance { .. } => None,
        }
    }
}

/// 路由编译期固化的互斥协议目标（非法状态不可表示）。
///
/// # 设计原理（Why）
/// 将原本并列在 [`CompiledRoute`] 中的 `executor`、`direct_target`、`service_slot`、
/// `static_target`、`grpc_binding` 收敛为单一互斥枚举：
/// - 编译期杜绝“静态路由带直连目标”“gRPC 路由缺绑定载荷”等非法组合；
/// - 将体积较大的 `CompiledTranscodeBinding` 装箱，缩减普通 HTTP 路由的常驻内存；
/// - 数据面直接按变体模式匹配，消除重复解构 `route.target` 与防御性错误码。
#[derive(Clone)]
pub enum CompiledTarget {
    /// 标准 HTTP / WebSocket 代理路由
    Http(CompiledUpstream),
    /// MCP 控制面/数据面路由
    Mcp,
    /// 本地静态站点路由
    Static(CompiledStaticTarget),
    /// HTTP/JSON ↔ gRPC 自动转码路由（编译期绑定预编译描述符与上游目标）
    GrpcTranscode {
        binding: Box<CompiledTranscodeBinding>,
        upstream: CompiledUpstream,
    },
}

impl CompiledTarget {
    /// 返回与当前目标一一对应的协议执行器（零分支映射）。
    #[inline]
    pub const fn executor(&self) -> RouteExecutor {
        match self {
            Self::Http(_) => RouteExecutor::Http,
            Self::Mcp => RouteExecutor::Mcp,
            Self::Static(_) => RouteExecutor::Static,
            Self::GrpcTranscode { .. } => RouteExecutor::GrpcTranscode,
        }
    }

    /// 返回关联的服务策略槽位（HTTP/gRPC 负载均衡目标有值）。
    #[inline]
    pub const fn service_slot(&self) -> Option<ServiceSlot> {
        match self {
            Self::Http(upstream) | Self::GrpcTranscode { upstream, .. } => upstream.service_slot(),
            Self::Mcp | Self::Static(_) => None,
        }
    }

    /// 返回网络上游目标（HTTP 与 gRPC 转码路由有值）。
    #[inline]
    pub const fn upstream(&self) -> Option<&CompiledUpstream> {
        match self {
            Self::Http(upstream) | Self::GrpcTranscode { upstream, .. } => Some(upstream),
            Self::Mcp | Self::Static(_) => None,
        }
    }

    /// 返回本地静态站点编译目标（仅 `Static` 变体有值）。
    #[inline]
    pub const fn static_target(&self) -> Option<&CompiledStaticTarget> {
        match self {
            Self::Static(target) => Some(target),
            _ => None,
        }
    }

    /// 返回 gRPC 转码预编译绑定载荷（仅 `GrpcTranscode` 变体有值）。
    #[inline]
    pub fn grpc_binding(&self) -> Option<&CompiledTranscodeBinding> {
        match self {
            Self::GrpcTranscode { binding, .. } => Some(binding.as_ref()),
            _ => None,
        }
    }
}

/// 路由编译期生成的协议执行计划。
///
/// 协议选择由 [`CompiledTarget::executor`] 单源推导，数据面仅执行该计划，
/// 避免通用代理主干反复检查 `UpstreamTarget`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteExecutor {
    Http,
    Mcp,
    Static,
    GrpcTranscode,
}

/// 单个路由的编译期执行载荷（仅含路由自身属性，与服务级策略和 LB 实例解耦）。
///
/// 通过将 `peer_policy` 与 `lb` 移出路由树、放入按服务索引的 [`super::ServiceRuntimePolicy`]，
/// 修改服务超时或全局超时不再触发十万/百万级显式路由重编译，同时缩减单条路由常驻内存。
#[derive(Clone)]
pub struct CompiledRoute {
    /// 编译期固化的互斥协议目标与执行载荷（单源驱动协议分派与上游装配）。
    pub target: CompiledTarget,
    pub plugins: PluginChain,
    /// 显式配置了 `route.timeout` 的路由在 `PolicySnapshot::route_timeout_policies`
    /// 中的强类型预合并超时槽位句柄，避免在数据面现场重算四级超时。
    pub timeout_slot: Option<RouteTimeoutSlot>,
    /// 显式配置了 `route.retry` 的路由级编译重试策略；未配置时回落服务级或默认策略。
    pub(crate) retry_policy: Option<CompiledRetryPolicy>,
    pub metrics: RouteMetricCache,
    /// 路由定义规范化指纹（含 uri/order/predicates/plugins/strip/static_mount/timeout），
    /// 供增量重建 O(1) 判定路由是否变化，避免逐字段深比较 HashMap 与 JSON 参数。
    pub(crate) definition_fingerprint: u64,
}

impl CompiledRoute {
    /// 返回编译期固化的协议执行器。
    #[inline]
    pub const fn executor(&self) -> RouteExecutor {
        self.target.executor()
    }

    /// 返回路由绑定的服务策略槽位（仅 `LoadBalance` 上游有值）。
    #[inline]
    pub const fn service_slot(&self) -> Option<ServiceSlot> {
        self.target.service_slot()
    }

    /// 返回本地静态站点编译目标（仅静态路由有值）。
    #[inline]
    pub const fn static_target(&self) -> Option<&CompiledStaticTarget> {
        self.target.static_target()
    }

    /// 返回 gRPC 转码预编译绑定载荷（仅 gRPC 转码路由有值）。
    #[inline]
    pub fn grpc_binding(&self) -> Option<&CompiledTranscodeBinding> {
        self.target.grpc_binding()
    }

    /// 判断本路由在后续钩子中是否需要锚定同代际 [`super::GatewayGeneration`] 快照。
    ///
    /// 仅当需要按槽位访问服务策略/路由超时、或解析同代际静态站点表时才需要锚定，
    /// 直连无自定义超时槽位的普通 HTTP 路由可免去每请求全局 `Arc::clone` 缓存行乒乓。
    #[inline]
    pub const fn needs_generation_anchor(&self) -> bool {
        self.service_slot().is_some()
            || self.timeout_slot.is_some()
            || matches!(self.target, CompiledTarget::Static(_))
    }
}
