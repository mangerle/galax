//! galax-core 模块实现了 Pingora 的 `ProxyHttp` trait，是整个网关的运行时执行引擎。
//! 它负责路由分发、过滤器链式驱动、服务实例挑选，并彻底规避了 Host/SNI 不匹配、死连接残留等工业级隐患。

pub mod engine;
pub mod error;
pub mod metrics;
pub mod tls;

// `GatewayCtx` 定义在 `galax-plugin` crate,使插件 trait 回调可直接以 `&mut GatewayCtx` 入参;
// 此处 re-export 保持 `galax_core::GatewayCtx` 引用路径不变。
pub use engine::{Gateway, build_plugin_cache};
pub use galax_plugin::GatewayCtx;
pub use tls::{GatewayTlsAcceptor, TlsCertificateManager};

use async_trait::async_trait;
use error::{GatewayErrorResponse, respond_short_circuit};

use galax_router::{TimeoutConfig, UpstreamTarget};
use log::{debug, error, info, warn};
use pingora::http::ResponseHeader;
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

#[async_trait]
impl ProxyHttp for Gateway {
    type CTX = GatewayCtx;

    fn new_ctx(&self) -> Self::CTX {
        GatewayCtx {
            matched_route: None,
            path_params: Vec::new(),
            target_instance: None,
            plugins: None,
            request_start: None,
            upstream_status: None,
            short_circuited: false,
            is_websocket: false,
            ws_active_counted: false,
        }
    }

    /// 2. 目标主机 IP 挑选与 HttpPeer 构建阶段。
    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        let route = ctx
            .matched_route
            .clone()
            .ok_or_else(|| pingora::Error::new_str("RouteMissing"))?;

        let is_tls = route.target.is_tls();

        // 提取路由关联 of Service 的配置（用于超时配置）
        let dynamic_config = self.base_config.load();
        let service_config = match &route.target {
            UpstreamTarget::LoadBalance { service_name, .. } => {
                dynamic_config.services.get(service_name)
            }
            _ => None,
        };
        let service_timeout = service_config.and_then(|s| s.timeout.as_ref());
        let route_timeout = route.timeout.as_ref();

        let (ip, port, sni_domain, protocol) = match &route.target {
            UpstreamTarget::LoadBalance {
                service_name,
                is_tls,
                protocol,
            } => {
                // 负载均衡模式：从微服务名称中解析
                let lb = self
                    .lb_registry
                    .get_or_create_load_balancer(service_name)
                    .await
                    .map_err(|_| pingora::Error::new_str("LoadBalancerError"))?;

                // 1. 获取当前所有可用的物理服务实例 (Arc 指针，零拷贝)
                let healthy_instances = lb.get_healthy_instances();

                // 2. 驱动负载均衡器实例过滤器，允许插件在此阶段筛选/排序实例
                let plugins = ctx.plugins.clone();
                let chosen_instance = if let Some(ref plugins) = plugins {
                    let mut instances = (*healthy_instances).clone();
                    for plugin in plugins.iter() {
                        if let Err(e) = plugin
                            .upstream_peer_filter(session, &mut instances, ctx)
                            .await
                        {
                            error!("负载均衡插件 [{}] 执行失败: {:?}", plugin.name(), e);
                        }
                    }
                    if instances.is_empty() {
                        return Err(pingora::Error::new_str("NoAvailableInstance"));
                    }
                    lb.choose(&instances)
                } else {
                    if healthy_instances.is_empty() {
                        return Err(pingora::Error::new_str("NoAvailableInstance"));
                    }
                    lb.choose(&healthy_instances)
                };

                // 3. 调用无状态/纯策略算法进行决策
                let instance = chosen_instance.ok_or_else(|| {
                    error!("负载均衡决策器未能为服务 [{}] 挑选出可用实例", service_name);
                    pingora::Error::new_str("NoAvailableInstance")
                })?;

                info!(
                    "成功挑选微服务 [{}] 后端实例: {}:{}",
                    service_name, instance.ip, instance.port
                );

                let sni = if *is_tls {
                    service_name.to_string()
                } else {
                    "".to_string()
                };

                // 递增活跃连接数（用于最少连接数算法）
                instance
                    .active_conns
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                ctx.target_instance = Some(instance.clone()); // 仅克隆 Arc 指针

                (instance.ip.clone(), instance.port, sni, *protocol)
            }
            UpstreamTarget::Direct {
                host,
                is_tls,
                protocol,
            } => {
                // 静态直连模式:支持 host:port、[IPv6]:port、纯 host(默认端口)。
                // 解析分两路,避免阻塞 tokio worker 线程:
                //  - IP 字面量(IPv4/IPv6):SocketAddr::from_str 直接构造,零 DNS、零阻塞;
                //  - 域名:tokio::net::lookup_host 异步解析(spawn_blocking 兜底,不阻塞 worker)。
                // 注:不能把域名直接交给 HttpPeer——其 new() 内部会同步 to_socket_addrs(),
                //     仍会阻塞 worker,故必须在此预先解析为 IP。
                let default_port: u16 = if *is_tls { 443 } else { 80 };

                let (socket_addr, sni) = if let Ok(addr) = SocketAddr::from_str(host) {
                    // host 本身是 IP:port 或 [IPv6]:port,零 DNS;SNI 用 IP
                    (addr, addr.ip().to_string())
                } else {
                    // 纯域名[:端口],从右侧分离端口(IPv6 已被上方 from_str 兜底,此处 rsplit 安全)
                    let (domain, port) = match host.rsplit_once(':') {
                        Some((d, p)) => (d.to_string(), p.parse::<u16>().unwrap_or(default_port)),
                        None => (host.to_string(), default_port),
                    };
                    let resolved = tokio::net::lookup_host((domain.as_str(), port))
                        .await
                        .map_err(|_| pingora::Error::new_str("DNSResolveFailed"))?
                        .next()
                        .ok_or_else(|| pingora::Error::new_str("DNSResolveFailed"))?;
                    (resolved, domain)
                };

                (
                    socket_addr.ip().to_string(),
                    socket_addr.port(),
                    sni,
                    *protocol,
                )
            }
        };

        // 规避方案 1：强制重写 Host 头与 TLS SNI 域名对齐，避免下游 Nginx 返回 400 Mismatch
        let peer_addr = (ip.as_str(), port);
        let host_header_value = if sni_domain.is_empty() {
            format!("{}:{}", ip, port)
        } else {
            sni_domain.clone()
        };
        session
            .req_header_mut()
            .insert_header("Host", &host_header_value)
            .map_err(|_| pingora::Error::new_str("HeaderWriteError"))?;

        debug!(
            "构建连接 Peer: 地址={:?}, TLS={}, SNI={:?}, 协议={:?}",
            peer_addr, is_tls, sni_domain, protocol
        );
        let mut peer = HttpPeer::new(peer_addr, is_tls, sni_domain);

        if protocol == galax_config::UpstreamProtocol::Http2 {
            peer.options.alpn = pingora::protocols::tls::ALPN::H2;
        }

        // 按四级优先级解析超时(路由级 > 服务级 > 全局 > 内置默认),并按协议映射到 Pingora 字段:
        peer.options.connection_timeout = Some(resolve_connect_timeout(
            route_timeout,
            service_timeout,
            self.global_connect_timeout,
        ));
        peer.options.read_timeout = Some(resolve_read_timeout(
            route_timeout,
            service_timeout,
            self.global_read_timeout,
            route.target.is_ws(),
        ));
        peer.options.write_timeout = Some(resolve_write_timeout(
            route_timeout,
            service_timeout,
            self.global_write_timeout,
            route.target.is_ws(),
        ));
        peer.options.idle_timeout = resolve_idle_timeout(
            route_timeout,
            service_timeout,
            self.global_idle_timeout,
            route.target.is_ws(),
        );
        peer.options.tcp_keepalive = resolve_tcp_keepalive(
            route_timeout,
            service_timeout,
            self.global_tcp_keepalive_idle,
            self.global_tcp_keepalive_interval,
            self.global_tcp_keepalive_count,
        );

        Ok(Box::new(peer))
    }

    /// 1. 路由检索与过滤器链驱动阶段。
    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<bool> {
        let state = self.state.load();
        let registry_guard = &state.route_registry;

        // 限制对 session 的不可变借用作用域，使后续短路及路径改写调用 &mut session 时不产生冲突
        let (match_result, request_uri) = {
            let req_header = session.req_header();
            let path = req_header.uri.path();
            let method = req_header.method.as_str();

            // 检索匹配的路由规则 (采用闭包以延迟、按需零拷贝获取请求头，极大优化普通匹配与404性能)
            let res = registry_guard.match_route(path, method, |name| {
                req_header
                    .headers
                    .get(name)
                    .and_then(|val| val.to_str().ok())
            });
            (res, req_header.uri.clone())
        };

        let (route, path_params) = match match_result {
            Some(val) => val,
            None => {
                warn!("请求匹配失败 uri: {}", request_uri);
                // 可观测性:404 计入路由未命中与请求总数,标记短路以去重 logging
                metrics::ROUTE_MATCH_FAILURES.inc();
                let method = session.req_header().method.as_str();
                metrics::REQUESTS
                    .with_label_values(&["unmatched", method, "404"])
                    .inc();
                ctx.short_circuited = true;
                let err_json = GatewayErrorResponse::new_json(
                    None,
                    "Not Found",
                    &format!("请求匹配失败 uri: {}", request_uri),
                );
                let _ = respond_short_circuit(session, 404, &err_json, None).await;
                return Ok(true); // 返回 Ok(true) 表示请求短路，Pingora 不再转发
            }
        };
        ctx.matched_route = Some(route.clone());
        ctx.path_params = path_params;
        // 标记是否为 WebSocket 请求(决定是否记 duration histogram)
        ctx.is_websocket = route.target.is_ws();
        // WS 活跃连接计数推迟到 response_filter 收到 101 后(仅真正升级的连接才计入)

        debug!(
            "请求已成功匹配到路由 [{}] (目标 URI: {})",
            route.id, route.uri
        );

        // == 内置路径改写逻辑（strip_prefix 与 strip_index）==
        let uri = session.req_header().uri.clone();
        if let Some(new_path) = rewrite_path(uri.path(), route.strip_prefix, route.strip_index) {
            let new_uri_str = if let Some(query) = uri.query() {
                format!("{}?{}", new_path, query)
            } else {
                new_path
            };
            let new_uri: http::Uri = new_uri_str.parse().map_err(|e| {
                error!("解析内置改写后的 URI 失败: {:?}", e);
                pingora::Error::new_str("UriParseError")
            })?;
            session.req_header_mut().set_uri(new_uri);
            info!(
                "路由 [{}] 内置改写请求 URI 路径成功，当前路径为: {}",
                route.id,
                session.req_header().uri.path()
            );
        }

        // 串联执行前置插件(将查到的插件链缓存入 ctx.plugins 中以供后续阶段复用，避免重复 load)
        if let Some(plugins) = state.plugin_cache.get(&route.id) {
            ctx.plugins = Some(plugins.clone());
            for plugin in plugins.iter() {
                match plugin.request_filter(session, ctx).await {
                    Ok(galax_plugin::PluginAction::Continue) => {
                        // 插件允许继续
                    }
                    Ok(galax_plugin::PluginAction::ShortCircuit {
                        status,
                        body,
                        headers,
                    }) => {
                        info!("前置插件 [{}] 拦截了请求并触发了短路", plugin.name());
                        // 可观测性:插件短路拦截计数与请求总数
                        let route_id = ctx.route_id();
                        let method = session.req_header().method.as_str();
                        let mut buf = itoa::Buffer::new();
                        let status_str = buf.format(status);
                        metrics::PLUGIN_SHORT_CIRCUITS
                            .with_label_values(&[route_id, plugin.name(), status_str])
                            .inc();
                        metrics::REQUESTS
                            .with_label_values(&[route_id, method, status_str])
                            .inc();
                        ctx.short_circuited = true;
                        let _ = respond_short_circuit(session, status, &body, headers).await;
                        return Ok(true); // 中断后续流程
                    }
                    Err(e) => {
                        error!("前置插件 [{}] 执行异常: {:?}", plugin.name(), e);
                        // 可观测性:插件异常计 500
                        let route_id = ctx.route_id();
                        let method = session.req_header().method.as_str();
                        metrics::REQUESTS
                            .with_label_values(&[route_id, method, "500"])
                            .inc();
                        ctx.short_circuited = true;
                        let err_json = GatewayErrorResponse::new_json(
                            None,
                            "Internal Server Error",
                            &format!("网关内部插件执行失败: {}", e),
                        );
                        let _ = respond_short_circuit(session, 500, &err_json, None).await;
                        return Ok(true);
                    }
                }
            }
        }

        Ok(false) // 返回 Ok(false)，通知 Pingora 继续向后走，进入 upstream_peer 挑选目标主机
    }

    /// 0. 请求最早期埋点阶段:在任何下游模块与业务逻辑之前记录请求起始时间、
    /// 递增并发请求数。此阶段无法短路(返回 `Result<()>`),仅做无路由依赖的初始化。
    async fn early_request_filter(
        &self,
        _session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        // 可观测性埋点:记录请求起始时间,递增并发请求数
        ctx.request_start = Some(std::time::Instant::now());
        metrics::ACTIVE_REQUESTS.inc();
        Ok(())
    }

    /// 4. 响应过滤阶段：执行配置的后置插件，支持改写响应头部。
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        // 捕获上游响应状态码,供 logging 阶段提交 REQUESTS 指标
        ctx.upstream_status = Some(upstream_response.status.as_u16());
        // WebSocket 升级成功(101)时计入 WS 活跃连接,logging 阶段据此 dec
        if ctx.is_websocket && ctx.upstream_status == Some(101) && !ctx.ws_active_counted {
            metrics::WS_ACTIVE_CONNECTIONS.inc();
            ctx.ws_active_counted = true;
        }
        let plugins = ctx.plugins.clone();
        if let Some(ref plugins) = plugins {
            for plugin in plugins.iter() {
                if let Err(e) = plugin
                    .response_filter(session, upstream_response, ctx)
                    .await
                {
                    error!("后置插件 [{}] 执行失败: {:?}", plugin.name(), e);
                }
            }
        }
        Ok(())
    }

    /// 5. 请求日志阶段：在请求生命周期完全结束时，释放活跃连接并执行配置的日志监控插件
    async fn logging(
        &self,
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut Self::CTX,
    ) {
        // 请求结束，扣减实例级活跃连接数
        if let Some(ref inst) = ctx.target_instance {
            inst.active_conns
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        // 并发请求数指标:仅在 early_request_filter 执行过(已 inc)时 dec。
        // early_request_filter 在所有路径(含内置下游模块失败)之前执行,
        // 且 Pingora 任何错误路径都会走到 logging,故 inc/dec 必然成对,不会变负。
        if ctx.request_start.is_some() {
            metrics::ACTIVE_REQUESTS.dec();
        }
        // WS 活跃连接:仅在 response_filter 收到 101(已 inc)时 dec
        if ctx.ws_active_counted {
            metrics::WS_ACTIVE_CONNECTIONS.dec();
        }

        // 在块内完成所有指标标签提取与提交,确保对 session/ctx 的借用不延伸到后续插件调用
        {
            let method = session.req_header().method.as_str();
            let route = ctx.route_id();

            // 非短路请求在此统一计 REQUESTS(短路请求已在 request_filter 计过)
            if !ctx.short_circuited {
                let status = ctx.upstream_status.unwrap_or(0);
                let mut buf = itoa::Buffer::new();
                let status_str = buf.format(status);
                metrics::REQUESTS
                    .with_label_values(&[route, method, status_str])
                    .inc();
            }

            // 非 WebSocket 请求记录端到端耗时(WS 的 elapsed 为连接时长,语义不符)
            if !ctx.is_websocket {
                if let Some(start) = ctx.request_start {
                    let elapsed = start.elapsed().as_secs_f64();
                    metrics::REQUEST_DURATION
                        .with_label_values(&[route, method])
                        .observe(elapsed);
                }
            }
        }

        let _ = e;
        let plugins = ctx.plugins.clone();
        if let Some(ref plugins) = plugins {
            for plugin in plugins.iter() {
                plugin.logging(session, ctx).await;
            }
        }
    }

    /// 6. 统一错误代理阶段：捕获网关遇到的一切致命错误（如连不上上游、无可用实例等），并向客户端输出友好的 JSON 错误体。
    async fn fail_to_proxy(
        &self,
        session: &mut Session,
        e: &pingora::Error,
        ctx: &mut Self::CTX,
    ) -> pingora::proxy::FailToProxy
    where
        Self::CTX: Send + Sync,
    {
        let target_service = ctx
            .matched_route
            .as_ref()
            .map(|r| match &r.target {
                UpstreamTarget::LoadBalance { service_name, .. } => service_name.clone(),
                UpstreamTarget::Direct { host, .. } => host.clone(),
            })
            .unwrap_or_else(|| "未知服务".to_string());

        let (status_code, err_code, err_msg) = match e.esource() {
            pingora::ErrorSource::Upstream => (
                502,
                "CONNECT_UPSTREAM_FAILED",
                format!(
                    "连接上游服务 [{}] 失败，目标服务可能已下线或网络不可达",
                    target_service
                ),
            ),
            _ => {
                if e.to_string().contains("NoAvailableInstance") {
                    (
                        503,
                        "NO_AVAILABLE_INSTANCE",
                        format!(
                            "微服务 [{}] 当前在注册中心没有可用的健康节点实例",
                            target_service
                        ),
                    )
                } else {
                    (
                        500,
                        "GATEWAY_INTERNAL_ERROR",
                        format!("网关代理服务 [{}] 过程中遭遇内部异常", target_service),
                    )
                }
            }
        };

        // 可观测性:上游错误计数(不设 short_circuited,由 logging 统一计 REQUESTS)
        let route_id = ctx.route_id();
        let error_type = match status_code {
            502 => "connect_upstream_failed",
            503 => "no_available_instance",
            _ => "internal_error",
        };
        metrics::UPSTREAM_ERRORS
            .with_label_values(&[route_id, error_type])
            .inc();
        ctx.upstream_status = Some(status_code);

        let err_json = GatewayErrorResponse::new_json(Some(err_code), "Gateway Error", &err_msg);

        // 使用我们自带的短路逻辑向客户端输出头部和内容，确保客户端绝不悬挂，且能收到中文报错 JSON
        let _ = respond_short_circuit(session, status_code, &err_json, None).await;

        pingora::proxy::FailToProxy {
            error_code: status_code,
            can_reuse_downstream: false,
        }
    }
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
    if let Some(count) = strip_prefix.filter(|&c| segments.len() >= c) {
        segments = segments[count..].to_vec();
        new_path_changed = true;
    }

    // 2. 处理 strip_index (裁剪第 N 个前缀，1-indexed)
    if let Some(idx) = strip_index.filter(|&i| i >= 1 && segments.len() >= i) {
        segments.remove(idx - 1);
        new_path_changed = true;
    }

    if new_path_changed {
        Some("/".to_string() + &segments.join("/"))
    } else {
        None
    }
}

/// 按四级优先级解析 TCP 建连超时: 路由级 > 服务级 > 全局静态配置 > 内置默认 5s。
fn resolve_connect_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
) -> Duration {
    const CONNECT_DEFAULT: Duration = Duration::from_secs(5);
    route_timeout
        .and_then(|t| t.connect)
        .or_else(|| service_timeout.and_then(|t| t.connect))
        .map(Duration::from_secs)
        .or(global)
        .unwrap_or(CONNECT_DEFAULT)
}

/// 按四级优先级解析读响应超时: 路由级 > 服务级 > 全局静态配置 > 内置默认(HTTP 30s, WS 300s)。
fn resolve_read_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
    is_ws: bool,
) -> Duration {
    const HTTP_DEFAULT: Duration = Duration::from_secs(30);
    const WS_DEFAULT: Duration = Duration::from_secs(300);
    route_timeout
        .and_then(|t| t.read)
        .or_else(|| service_timeout.and_then(|t| t.read))
        .map(Duration::from_secs)
        .or(global)
        .unwrap_or(if is_ws { WS_DEFAULT } else { HTTP_DEFAULT })
}

/// 按四级优先级解析写上游超时: 路由级 > 服务级 > 全局静态配置 > 内置默认(HTTP 30s, WS 300s)。
fn resolve_write_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
    is_ws: bool,
) -> Duration {
    const HTTP_DEFAULT: Duration = Duration::from_secs(30);
    const WS_DEFAULT: Duration = Duration::from_secs(300);
    route_timeout
        .and_then(|t| t.write)
        .or_else(|| service_timeout.and_then(|t| t.write))
        .map(Duration::from_secs)
        .or(global)
        .unwrap_or(if is_ws { WS_DEFAULT } else { HTTP_DEFAULT })
}

/// 按四级优先级解析连接池空闲超时: 路由级 > 服务级 > 全局静态配置 > 内置默认(HTTP 30s, WS None)。
fn resolve_idle_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
    is_ws: bool,
) -> Option<Duration> {
    const HTTP_DEFAULT: Duration = Duration::from_secs(30);
    if is_ws {
        return None;
    }
    let timeout = route_timeout
        .and_then(|t| t.idle)
        .or_else(|| service_timeout.and_then(|t| t.idle))
        .map(Duration::from_secs)
        .or(global)
        .unwrap_or(HTTP_DEFAULT);
    Some(timeout)
}

/// 按四级优先级解析上游 TCP Keepalive 保活配置: 路由级 > 服务级 > 全局静态配置 > 默认不开启。
/// 只有当配置了 tcp_keepalive 且其内部配置了 idle，才判定为启用 TCP Keepalive。
/// 启用后，如果 interval 或 count 缺省，将分别以默认的 10 秒 和 3 次 作为缺省值。
fn resolve_tcp_keepalive(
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
            user_timeout: std::time::Duration::from_secs(0),
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rewrite_path() {
        // 1. 仅 strip_prefix
        assert_eq!(
            rewrite_path("/api/v1/user/info", Some(1), None),
            Some("/v1/user/info".to_string())
        );
        assert_eq!(
            rewrite_path("/api/v1/user/info", Some(2), None),
            Some("/user/info".to_string())
        );
        assert_eq!(
            rewrite_path("/api/v1/user/info", Some(4), None),
            Some("/".to_string())
        );
        assert_eq!(rewrite_path("/api/v1/user/info", Some(5), None), None); // 超出范围不改写

        // 2. 仅 strip_index (1-indexed)
        assert_eq!(
            rewrite_path("/api/v1/user/info", None, Some(1)),
            Some("/v1/user/info".to_string())
        ); // 裁掉 api
        assert_eq!(
            rewrite_path("/api/v1/user/info", None, Some(2)),
            Some("/api/user/info".to_string())
        ); // 裁掉 v1
        assert_eq!(
            rewrite_path("/api/v1/user/info", None, Some(4)),
            Some("/api/v1/user".to_string())
        ); // 裁掉 info
        assert_eq!(rewrite_path("/api/v1/user/info", None, Some(5)), None); // 超出范围不改写

        // 3. 同时配置
        // 先裁剪前 1 个 -> ["v1", "user", "info"]，再裁第 2 个 (此时第 2 个是 user) -> ["v1", "info"]
        assert_eq!(
            rewrite_path("/api/v1/user/info", Some(1), Some(2)),
            Some("/v1/info".to_string())
        );

        // 4. 不配置任何参数
        assert_eq!(rewrite_path("/api/v1/user/info", None, None), None);
    }

    // ====================== resolve_timeout 单测 ======================

    use galax_router::{TcpKeepaliveConfig, TimeoutConfig};

    #[test]
    fn test_resolve_idle_timeout_route_level_overrides_global() {
        let route_timeout = Some(TimeoutConfig {
            idle: Some(90),
            ..Default::default()
        });
        let service_timeout = Some(TimeoutConfig {
            idle: Some(70),
            ..Default::default()
        });

        // 1. 路由级 90s 应覆盖服务级 70s 和全局 60s
        assert_eq!(
            resolve_idle_timeout(
                route_timeout.as_ref(),
                service_timeout.as_ref(),
                Some(Duration::from_secs(60)),
                false
            ),
            Some(Duration::from_secs(90))
        );

        // 2. 路由未配置，服务级 70s 应该覆盖全局 60s
        assert_eq!(
            resolve_idle_timeout(
                None,
                service_timeout.as_ref(),
                Some(Duration::from_secs(60)),
                false
            ),
            Some(Duration::from_secs(70))
        );

        // 3. 路由与服务均未配，以全局 60s 为准
        assert_eq!(
            resolve_idle_timeout(None, None, Some(Duration::from_secs(60)), false),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn test_resolve_idle_timeout_ws_is_always_none() {
        // WS 路由不论怎么配 idle 永远返回 None
        let route_timeout = Some(TimeoutConfig {
            idle: Some(90),
            ..Default::default()
        });
        assert_eq!(
            resolve_idle_timeout(
                route_timeout.as_ref(),
                None,
                Some(Duration::from_secs(60)),
                true
            ),
            None
        );
    }

    #[test]
    fn test_resolve_connect_timeout_overrides() {
        let route_timeout = Some(TimeoutConfig {
            connect: Some(10),
            ..Default::default()
        });
        let service_timeout = Some(TimeoutConfig {
            connect: Some(7),
            ..Default::default()
        });

        // 1. 路由级优先
        assert_eq!(
            resolve_connect_timeout(
                route_timeout.as_ref(),
                service_timeout.as_ref(),
                Some(Duration::from_secs(3))
            ),
            Duration::from_secs(10)
        );

        // 2. 服务级优先
        assert_eq!(
            resolve_connect_timeout(None, service_timeout.as_ref(), Some(Duration::from_secs(3))),
            Duration::from_secs(7)
        );

        // 3. 全局优先
        assert_eq!(
            resolve_connect_timeout(None, None, Some(Duration::from_secs(3))),
            Duration::from_secs(3)
        );

        // 4. 默认值兜底 (5s)
        assert_eq!(
            resolve_connect_timeout(None, None, None),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn test_resolve_tcp_keepalive() {
        // 1. 路由级配置优先
        let route_timeout = Some(TimeoutConfig {
            tcp_keepalive: Some(TcpKeepaliveConfig {
                idle: Some(50),
                interval: Some(15),
                count: Some(5),
            }),
            ..Default::default()
        });
        let service_timeout = Some(TimeoutConfig {
            tcp_keepalive: Some(TcpKeepaliveConfig {
                idle: Some(40),
                interval: Some(12),
                count: Some(4),
            }),
            ..Default::default()
        });

        let res = resolve_tcp_keepalive(
            route_timeout.as_ref(),
            service_timeout.as_ref(),
            Some(Duration::from_secs(60)),
            Some(Duration::from_secs(10)),
            Some(3),
        );
        assert!(res.is_some());
        let keepalive = res.unwrap();
        assert_eq!(keepalive.idle, Duration::from_secs(50));
        assert_eq!(keepalive.interval, Duration::from_secs(15));
        assert_eq!(keepalive.count, 5);

        // 2. 服务级配置优先
        let res2 = resolve_tcp_keepalive(
            None,
            service_timeout.as_ref(),
            Some(Duration::from_secs(60)),
            Some(Duration::from_secs(10)),
            Some(3),
        );
        assert!(res2.is_some());
        let keepalive2 = res2.unwrap();
        assert_eq!(keepalive2.idle, Duration::from_secs(40));
        assert_eq!(keepalive2.interval, Duration::from_secs(12));
        assert_eq!(keepalive2.count, 4);

        // 3. 全局配置回落与缺省
        // 全局只配了 idle=30，其他未配
        let res3 = resolve_tcp_keepalive(None, None, Some(Duration::from_secs(30)), None, None);
        assert!(res3.is_some());
        let keepalive3 = res3.unwrap();
        assert_eq!(keepalive3.idle, Duration::from_secs(30));
        assert_eq!(keepalive3.interval, Duration::from_secs(10)); // 默认 10s
        assert_eq!(keepalive3.count, 3); // 默认 3次

        // 4. 不启用 TCP Keepalive
        let res4 = resolve_tcp_keepalive(None, None, None, None, None);
        assert!(res4.is_none());
    }
}
