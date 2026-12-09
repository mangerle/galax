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

/// Prometheus method 标签降基数:HTTP/1.1 允许任意扩展方法,客户端可直接用
/// 随机 token 构造 method;若原样作为标签,REQUESTS/REQUEST_DURATION 的基数
/// 将随流量无限膨胀(对比 MCP 侧 JSON-RPC 方法白名单 metric_method_label)。
/// 标准方法集合内保留原名,其余统一归并为 "other"。返回 &'static str 零分配。
pub(crate) fn metric_method_label(method: &str) -> &'static str {
    match method {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "PATCH" => "PATCH",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        "TRACE" => "TRACE",
        "CONNECT" => "CONNECT",
        _ => "other",
    }
}

/// Prometheus HTTP 状态码标签静态映射:
/// 将标准 HTTP 状态码快速映射为 &'static str，完全消除热路径上的 itoa 格式化计算，
/// 并对非标状态码按区间归并降基数，防止指标维度膨胀。
pub(crate) fn metric_status_label(status: u16) -> &'static str {
    match status {
        100 => "100",
        101 => "101",
        200 => "200",
        201 => "201",
        202 => "202",
        204 => "204",
        206 => "206",
        301 => "301",
        302 => "302",
        304 => "304",
        307 => "307",
        308 => "308",
        400 => "400",
        401 => "401",
        403 => "403",
        404 => "404",
        405 => "405",
        408 => "408",
        409 => "409",
        410 => "410",
        411 => "411",
        412 => "412",
        413 => "413",
        414 => "414",
        415 => "415",
        416 => "416",
        422 => "422",
        429 => "429",
        499 => "499",
        500 => "500",
        501 => "501",
        502 => "502",
        503 => "503",
        504 => "504",
        505 => "505",
        other => match other {
            200..=299 => "2xx",
            300..=399 => "3xx",
            400..=499 => "4xx",
            500..=599 => "5xx",
            _ => "other",
        },
    }
}

pub(crate) fn record_request(route: &str, method: &str, status: u16) {
    let status_str = metric_status_label(status);
    crate::metrics::REQUESTS
        .with_label_values(&[route, metric_method_label(method), status_str])
        .inc();
}

/// 核心路径改写函数（根据 strip_prefix 和 strip_index 重新构造路径）
pub fn rewrite_path(
    path: &str,
    strip_prefix: Option<usize>,
    strip_index: Option<usize>,
) -> Option<String> {
    let mut new_path_changed = false;
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    // 1. 处理 strip_prefix (裁剪前 N 个前缀)
    //    段数不足时按可用段裁剪(与 Spring StripPrefix 裁空行为一致,不静默跳过);
    //    strip_prefix=0 视为未配置,不触发改写。
    if let Some(count) = strip_prefix.filter(|&c| c > 0) {
        let n = count.min(segments.len());
        if n > 0 {
            segments.drain(..n);
            new_path_changed = true;
        }
    }

    // 2. 处理 strip_index (裁剪第 N 个前缀，1-indexed)
    if let Some(idx) = strip_index.filter(|&i| i >= 1 && segments.len() >= i) {
        segments.remove(idx - 1);
        new_path_changed = true;
    }

    if new_path_changed {
        let mut rewritten = "/".to_string() + &segments.join("/");
        if path.len() > 1 && path.ends_with('/') && !rewritten.ends_with('/') {
            rewritten.push('/');
        }
        Some(rewritten)
    } else {
        None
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metric_method_label_standard_kept_other_bucketed() {
        // 回归:扩展方法(如扫描器随机 token)不得进入 Prometheus 标签
        assert_eq!(metric_method_label("GET"), "GET");
        assert_eq!(metric_method_label("POST"), "POST");
        assert_eq!(metric_method_label("CONNECT"), "CONNECT");
        assert_eq!(metric_method_label("FOOBAR"), "other");
        assert_eq!(metric_method_label("get"), "other");
        assert_eq!(metric_method_label(""), "other");
    }

    #[test]
    fn test_metric_status_label_standard_and_bucketed() {
        // 标准状态码精确映射为静态字符串
        assert_eq!(metric_status_label(200), "200");
        assert_eq!(metric_status_label(204), "204");
        assert_eq!(metric_status_label(400), "400");
        assert_eq!(metric_status_label(404), "404");
        assert_eq!(metric_status_label(429), "429");
        assert_eq!(metric_status_label(500), "500");
        assert_eq!(metric_status_label(502), "502");

        // 非标状态码区间降基数
        assert_eq!(metric_status_label(299), "2xx");
        assert_eq!(metric_status_label(498), "4xx");
        assert_eq!(metric_status_label(599), "5xx");
        assert_eq!(metric_status_label(999), "other");
        assert_eq!(metric_status_label(0), "other");
    }

    #[test]
    fn test_rewrite_path_preserves_trailing_slash() {
        // 1. strip_prefix 保留尾部斜杠
        assert_eq!(
            rewrite_path("/api/v1/users/", Some(2), None),
            Some("/users/".to_string())
        );
        assert_eq!(
            rewrite_path("/api/v1/users", Some(2), None),
            Some("/users".to_string())
        );

        // 2. 剥离至根路径时保持单斜杠
        assert_eq!(
            rewrite_path("/api/v1/", Some(2), None),
            Some("/".to_string())
        );
        assert_eq!(
            rewrite_path("/api/v1", Some(2), None),
            Some("/".to_string())
        );

        // 3. strip_index 保留尾部斜杠
        assert_eq!(
            rewrite_path("/api/v1/orders/", None, Some(1)),
            Some("/v1/orders/".to_string())
        );
    }
}
