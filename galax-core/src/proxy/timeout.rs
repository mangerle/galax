use std::collections::BTreeMap;
use std::time::Duration;

use galax_common::{ServiceConfig, TimeoutConfig, UpstreamProtocol};
use galax_router::{Route, UpstreamTarget};
use pingora::protocols::TcpKeepalive;
use pingora::protocols::tls::ALPN;
use pingora::upstreams::peer::HttpPeer;

/// 编译期预计算的 Upstream Peer 策略（ALPN + 四级超时 + TCP Keepalive）。
///
/// 在控制面构建 `CompiledRoute` 时一次性计算并固化到路由快照中，
/// 彻底消除数据面 `upstream_peer` 每次请求加锁/无锁读 `base_config` + `global_timeouts` 重算的开销。
#[derive(Debug, Clone)]
pub struct PrecomputedPeerPolicy {
    pub alpn: Option<ALPN>,
    pub connection_timeout: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub tcp_keepalive: Option<TcpKeepalive>,
}

impl PrecomputedPeerPolicy {
    /// 根据路由定义、服务级配置与全局超时基线在控制面预计算 Peer 策略。
    pub(crate) fn from_route(
        route: &Route,
        services: &BTreeMap<String, ServiceConfig>,
        global: &GlobalTimeouts,
    ) -> Self {
        let (protocol, service_timeout) = match &route.target {
            UpstreamTarget::LoadBalance {
                service_name,
                protocol,
                ..
            } => (
                *protocol,
                services.get(service_name).and_then(|s| s.timeout.as_ref()),
            ),
            UpstreamTarget::Direct { protocol, .. } => (*protocol, None),
            UpstreamTarget::Mcp => (UpstreamProtocol::Http, None),
        };
        let route_timeout = route.timeout.as_ref();
        let is_ws = route.target.is_ws();

        Self {
            alpn: (protocol == UpstreamProtocol::Http2).then_some(ALPN::H2),
            connection_timeout: resolve_connect_timeout(
                route_timeout,
                service_timeout,
                global.connect,
            ),
            read_timeout: resolve_read_timeout(route_timeout, service_timeout, global.read, is_ws),
            write_timeout: resolve_write_timeout(
                route_timeout,
                service_timeout,
                global.write,
                is_ws,
            ),
            idle_timeout: resolve_idle_timeout(route_timeout, service_timeout, global.idle, is_ws),
            tcp_keepalive: resolve_tcp_keepalive(
                route_timeout,
                service_timeout,
                global.tcp_keepalive_idle,
                global.tcp_keepalive_interval,
                global.tcp_keepalive_count,
            ),
        }
    }

    /// 将预计算策略直接写入 [`HttpPeer`]，零查表与零计算。
    #[inline]
    pub fn apply_to(&self, peer: &mut HttpPeer) {
        if let Some(ref alpn) = self.alpn {
            peer.options.alpn = alpn.clone();
        }
        peer.options.connection_timeout = Some(self.connection_timeout);
        peer.options.read_timeout = Some(self.read_timeout);
        peer.options.write_timeout = Some(self.write_timeout);
        peer.options.idle_timeout = self.idle_timeout;
        peer.options.tcp_keepalive = self.tcp_keepalive.clone();
    }
}

/// 全局上游超时基线,由启动配置的 [`TimeoutConfig`] 解析而来(秒 -> Duration)。
///
/// 收敛 [`Gateway`](crate::engine::Gateway) 此前散落的 7 个 `global_*` 字段,
/// `apply_peer_options` 与 MCP upstream 路径统一从此结构读取。
#[derive(Clone)]
pub(crate) struct GlobalTimeouts {
    pub(crate) connect: Option<Duration>,
    pub(crate) read: Option<Duration>,
    pub(crate) write: Option<Duration>,
    pub(crate) idle: Option<Duration>,
    pub(crate) tcp_keepalive_idle: Option<Duration>,
    pub(crate) tcp_keepalive_interval: Option<Duration>,
    pub(crate) tcp_keepalive_count: Option<u64>,
}

impl GlobalTimeouts {
    pub(crate) fn from_config(tc: &TimeoutConfig) -> Self {
        let (tcp_keepalive_idle, tcp_keepalive_interval, tcp_keepalive_count) = tc
            .tcp_keepalive
            .as_ref()
            .map(|tk| {
                (
                    tk.idle.map(Duration::from_secs),
                    tk.interval.map(Duration::from_secs),
                    tk.count,
                )
            })
            .unwrap_or((None, None, None));
        Self {
            connect: tc.connect.map(Duration::from_secs),
            read: tc.read.map(Duration::from_secs),
            write: tc.write.map(Duration::from_secs),
            idle: tc.idle.map(Duration::from_secs),
            tcp_keepalive_idle,
            tcp_keepalive_interval,
            tcp_keepalive_count,
        }
    }
}

fn resolve_timeout_base(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
    pick: fn(&TimeoutConfig) -> Option<u64>,
) -> Option<Duration> {
    route_timeout
        .and_then(pick)
        .or_else(|| service_timeout.and_then(pick))
        .map(Duration::from_secs)
        .or(global)
}

/// 按四级优先级解析 TCP 建连超时: 路由级 > 服务级 > 全局静态配置 > 内置默认 5s。
pub(crate) fn resolve_connect_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
) -> Duration {
    const CONNECT_DEFAULT: Duration = Duration::from_secs(5);
    resolve_timeout_base(route_timeout, service_timeout, global, |t| t.connect)
        .unwrap_or(CONNECT_DEFAULT)
}

/// 按四级优先级解析读响应超时: 路由级 > 服务级 > 全局静态配置 > 内置默认(HTTP 30s, WS 300s)。
pub(crate) fn resolve_read_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
    is_ws: bool,
) -> Duration {
    const HTTP_DEFAULT: Duration = Duration::from_secs(30);
    const WS_DEFAULT: Duration = Duration::from_secs(300);
    resolve_timeout_base(route_timeout, service_timeout, global, |t| t.read).unwrap_or(if is_ws {
        WS_DEFAULT
    } else {
        HTTP_DEFAULT
    })
}

/// 按四级优先级解析写上游超时: 路由级 > 服务级 > 全局静态配置 > 内置默认(HTTP 30s, WS 300s)。
pub(crate) fn resolve_write_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
    is_ws: bool,
) -> Duration {
    const HTTP_DEFAULT: Duration = Duration::from_secs(30);
    const WS_DEFAULT: Duration = Duration::from_secs(300);
    resolve_timeout_base(route_timeout, service_timeout, global, |t| t.write).unwrap_or(if is_ws {
        WS_DEFAULT
    } else {
        HTTP_DEFAULT
    })
}

/// 按四级优先级解析连接池空闲超时: 路由级 > 服务级 > 全局静态配置 > 内置默认(HTTP 30s, WS None)。
pub(crate) fn resolve_idle_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
    is_ws: bool,
) -> Option<Duration> {
    const HTTP_DEFAULT: Duration = Duration::from_secs(30);
    if is_ws {
        return None;
    }
    let timeout = resolve_timeout_base(route_timeout, service_timeout, global, |t| t.idle)
        .unwrap_or(HTTP_DEFAULT);
    Some(timeout)
}

/// 按四级优先级解析上游 TCP Keepalive 保活配置。
pub(crate) fn resolve_tcp_keepalive(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global_idle: Option<Duration>,
    global_interval: Option<Duration>,
    global_count: Option<u64>,
) -> Option<pingora::protocols::TcpKeepalive> {
    let keepalive_cfg = route_timeout
        .and_then(|t| t.tcp_keepalive.as_ref())
        .or_else(|| service_timeout.and_then(|t| t.tcp_keepalive.as_ref()));

    let idle = keepalive_cfg
        .and_then(|c| c.idle)
        .map(Duration::from_secs)
        .or(global_idle);

    if let Some(idle_val) = idle {
        let interval = keepalive_cfg
            .and_then(|c| c.interval)
            .map(Duration::from_secs)
            .or(global_interval)
            .unwrap_or(Duration::from_secs(10));
        let count = keepalive_cfg
            .and_then(|c| c.count)
            .or(global_count)
            .unwrap_or(3);
        Some(pingora::protocols::TcpKeepalive {
            idle: idle_val,
            interval,
            count: count as usize,
            #[cfg(unix)]
            user_timeout: Duration::from_secs(0),
        })
    } else {
        None
    }
}
