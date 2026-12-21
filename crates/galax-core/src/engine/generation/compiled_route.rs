//! 路由编译期目标与执行载荷契约（三态开放内核：`Proxy` / `Local` / `Hybrid`）。

use std::net::SocketAddr;
use std::sync::Arc;

use galax_model::UpstreamProtocol;

use super::policy::{RouteTimeoutSlot, ServiceSlot};
use crate::engine::builder::PluginChain;
use crate::metrics::RouteMetricCache;
use crate::proxy::protocol::{HybridRouteHandler, LocalRouteHandler, StreamCodecFactory};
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

/// 编译期固化的网络上游目标（由普通 HTTP/WS 与流式协议转码共享）。
#[derive(Clone)]
pub(crate) enum CompiledUpstream {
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
}

/// 路由编译期固化的三态开放执行目标（彻底消除闭集协议枚举与语义撒谎）。
///
/// # 设计原理（Why）
/// - [`CompiledTarget::Proxy`]：Pingora 原生流式代理路径；普通 HTTP/WS 为 `codec: None`
///   零虚表零分配热路径，流式转码协议通过 `codec` 挂载开放适配器；
/// - [`CompiledTarget::Local`]：纯本地终端处理器（如静态站点直出），编译期保证必在本地终结；
/// - [`CompiledTarget::Hybrid`]：混合协议处理器（如 MCP 控制面本地短路 + 数据面挂载流式会话转入上游）。
#[derive(Clone)]
pub(crate) enum CompiledTarget {
    /// Pingora 原生流式代理路由
    Proxy {
        upstream: CompiledUpstream,
        codec: Option<Arc<dyn StreamCodecFactory>>,
    },
    /// 纯本地终端处理器（必终结，永不回流到上游代理）
    Local(Arc<dyn LocalRouteHandler>),
    /// 混合协议处理器（允许本地短路或挂载流式编解码会话后转入上游代理）
    Hybrid(Arc<dyn HybridRouteHandler>),
}

impl CompiledTarget {
    /// 返回关联的服务策略槽位（仅 `Proxy` 负载均衡目标有值）。
    #[inline]
    pub(crate) const fn service_slot(&self) -> Option<ServiceSlot> {
        match self {
            Self::Proxy { upstream, .. } => upstream.service_slot(),
            Self::Local(_) | Self::Hybrid(_) => None,
        }
    }

    /// 返回网络上游目标（仅 `Proxy` 路由有值）。
    #[inline]
    pub(crate) const fn upstream(&self) -> Option<&CompiledUpstream> {
        match self {
            Self::Proxy { upstream, .. } => Some(upstream),
            Self::Local(_) | Self::Hybrid(_) => None,
        }
    }

    /// 返回可选流式协议会话工厂（仅 `Proxy` 协议转码路由有值）。
    #[inline]
    pub(crate) fn stream_codec(&self) -> Option<&Arc<dyn StreamCodecFactory>> {
        match self {
            Self::Proxy { codec, .. } => codec.as_ref(),
            Self::Local(_) | Self::Hybrid(_) => None,
        }
    }

    /// 返回纯本地终端处理器（仅 `Local` 路由有值）。
    #[inline]
    pub(crate) fn local_handler(&self) -> Option<&Arc<dyn LocalRouteHandler>> {
        match self {
            Self::Local(handler) => Some(handler),
            Self::Proxy { .. } | Self::Hybrid(_) => None,
        }
    }

    /// 返回混合协议处理器（仅 `Hybrid` 路由有值）。
    #[inline]
    pub(crate) fn hybrid_handler(&self) -> Option<&Arc<dyn HybridRouteHandler>> {
        match self {
            Self::Hybrid(handler) => Some(handler),
            Self::Proxy { .. } | Self::Local(_) => None,
        }
    }

    /// 是否保留客户端原始 Session URI（跳过内置 `strip_prefix`/`strip_index`）。
    #[inline]
    pub(crate) fn preserves_session_uri(&self) -> bool {
        match self {
            Self::Local(handler) => handler.preserves_session_uri(),
            Self::Hybrid(handler) => handler.preserves_session_uri(),
            Self::Proxy { .. } => false,
        }
    }
}

/// 单个路由的编译期执行载荷（仅含路由自身属性，与服务级策略和 LB 实例解耦）。
#[derive(Clone)]
pub struct CompiledRoute {
    /// 编译期固化的三态开放执行目标（`Proxy` / `Local` / `Hybrid`）。
    pub(crate) target: CompiledTarget,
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
    /// 返回路由绑定的服务策略槽位（仅 `LoadBalance` 上游有值）。
    #[inline]
    pub const fn service_slot(&self) -> Option<ServiceSlot> {
        self.target.service_slot()
    }

    /// 判断本路由在后续钩子中是否需要锚定同代际 [`super::GatewayGeneration`] 快照。
    ///
    /// 仅当需要按槽位访问服务策略/路由超时、或本地处理器声明需要代际视图时才锚定，
    /// 直连无自定义超时槽位的普通 HTTP 路由可免去每请求全局 `Arc::clone` 缓存行乒乓。
    #[inline]
    pub fn needs_generation_anchor(&self) -> bool {
        self.service_slot().is_some()
            || self.timeout_slot.is_some()
            || self
                .target
                .local_handler()
                .is_some_and(|h| h.needs_generation_anchor())
            || self
                .target
                .hybrid_handler()
                .is_some_and(|h| h.needs_generation_anchor())
    }
}
