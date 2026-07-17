//! galax-core 模块实现了 Pingora 的 `ProxyHttp` trait，是整个网关的运行时执行引擎。

pub mod engine;
pub mod error;
pub mod metrics;
pub mod tls;

pub use engine::{Gateway, McpRefreshService, build_plugin_cache};
pub use galax_plugin::GatewayCtx;
pub use tls::{GatewayTlsAcceptor, TlsCertificateManager};

use crate::error::{GatewayErrorResponse, respond_short_circuit};
use async_trait::async_trait;
use http::header::{CONTENT_LENGTH, TRANSFER_ENCODING};

use galax_router::{Route, TimeoutConfig, UpstreamTarget};
use log::{debug, error, info, warn};
use pingora::http::ResponseHeader;
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use std::net::SocketAddr;
use std::str::FromStr;
use std::time::Duration;

/// SSE 会话空闲超时:无消息到达即关闭,清理半开连接(设计文档 §10.3,默认 30 分钟)。
const SSE_IDLE_TIMEOUT: Duration = Duration::from_secs(1800);

/// MCP 上游响应体缓冲上限:超过则截断并返回错误标注,防 OOM(设计文档 §9)。
const MCP_RESPONSE_BUFFER_LIMIT: usize = 16 * 1024 * 1024;

fn record_request(route: &str, method: &str, status: u16) {
    let mut buf = itoa::Buffer::new();
    let status_str = buf.format(status);
    metrics::REQUESTS
        .with_label_values(&[route, method, status_str])
        .inc();
}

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
            mcp: None,
        }
    }

    /// 2. 目标主机 IP 挑选与 HttpPeer 构建阶段。
    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        // MCP 数据面:从 ctx.mcp 取上游,不依赖 matched_route(聚合入口无 route 命中)
        if let Some(mcp) = &ctx.mcp {
            let raw_service_name = mcp
                .upstream_service
                .clone()
                .ok_or_else(|| pingora::Error::new_str("McpUpstreamMissing"))?;
            let service_name = galax_mcp::strip_upstream_prefix(&raw_service_name).to_string();
            let (is_tls, protocol) = self
                .base_config
                .load()
                .services
                .get(&service_name)
                .map(|s| (s.tls, s.protocol))
                .unwrap_or((false, galax_config::UpstreamProtocol::Http));
            let (ip, port, sni_domain, _) = self
                .select_lb_peer(session, ctx, &service_name, is_tls, protocol)
                .await?;
            let mut peer = HttpPeer::new((ip.as_str(), port), is_tls, sni_domain);
            if protocol == galax_config::UpstreamProtocol::Http2 {
                peer.options.alpn = pingora::protocols::tls::ALPN::H2;
            }
            peer.options.connection_timeout = self.global_connect_timeout;
            peer.options.read_timeout = self.global_read_timeout;
            peer.options.write_timeout = self.global_write_timeout;
            peer.options.idle_timeout = self.global_idle_timeout;
            return Ok(Box::new(peer));
        }

        let route = ctx
            .matched_route
            .clone()
            .ok_or_else(|| pingora::Error::new_str("RouteMissing"))?;

        let is_tls = route.target.is_tls();

        let (ip, port, sni_domain, protocol) = match &route.target {
            UpstreamTarget::LoadBalance {
                service_name,
                is_tls: lb_tls,
                protocol: lb_proto,
            } => {
                self.select_lb_peer(session, ctx, service_name, *lb_tls, *lb_proto)
                    .await?
            }
            UpstreamTarget::Direct {
                host,
                is_tls: dir_tls,
                protocol: dir_proto,
            } => self.resolve_direct_peer(host, *dir_tls, *dir_proto).await?,
            UpstreamTarget::Mcp => {
                unreachable!("MCP 已在上方 ctx.mcp 分支提前返回")
            }
        };

        let peer_addr = (ip.as_str(), port);
        debug!(
            "构建连接 Peer: 地址={:?}, TLS={}, SNI={:?}, 协议={:?}",
            peer_addr, is_tls, sni_domain, protocol
        );
        let mut peer = HttpPeer::new(peer_addr, is_tls, sni_domain);
        self.apply_peer_options(&mut peer, protocol, route.as_ref());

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
                let base = self.base_config.load();
                let prefix = base.mcp.path_prefix.clone();
                let custom_paths: Vec<(String, Option<String>)> = base
                    .mcp_services
                    .iter()
                    .map(|s| (s.id.clone(), s.base_path.clone()))
                    .collect();
                drop(base);

                let mcp_nonempty = !self.state.load().mcp_registry.is_empty();
                let req_path = request_uri.path();
                let is_mcp = mcp_nonempty
                    && !matches!(
                        galax_mcp::match_endpoint_custom(req_path, &prefix, &custom_paths),
                        galax_mcp::EndpointMatch::NoMatch
                    );

                if is_mcp {
                    if self.handle_mcp_request(session, ctx).await? {
                        return Ok(true); // 控制面短路
                    }

                    // 数据面: 聚合/自定义入口无 route，手动关联 MCP 默认路由并挂载执行前置插件链 (问题 4)
                    let mcp_route = state
                        .route_registry
                        .get_routes()
                        .get(crate::engine::MCP_ROUTE_ID);
                    if let Some(route) = mcp_route {
                        ctx.matched_route = Some(route.clone());
                        if let Some(plugins) = state.plugin_cache.get(&route.id) {
                            ctx.plugins = Some(plugins.clone());
                            for plugin in plugins.iter() {
                                match plugin.request_filter(session, ctx).await {
                                    Ok(galax_plugin::PluginAction::Continue) => {}
                                    Ok(galax_plugin::PluginAction::ShortCircuit {
                                        status,
                                        body,
                                        headers,
                                    }) => {
                                        info!(
                                            "补漏前置插件 [{}] 拦截了请求并触发了短路",
                                            plugin.name()
                                        );
                                        let route_id = ctx.route_id();
                                        let method = session.req_header().method.as_str();
                                        let mut buf = itoa::Buffer::new();
                                        let status_str = buf.format(status);
                                        metrics::PLUGIN_SHORT_CIRCUITS
                                            .with_label_values(&[
                                                route_id,
                                                plugin.name(),
                                                status_str,
                                            ])
                                            .inc();
                                        record_request(route_id, method, status);
                                        ctx.short_circuited = true;
                                        let _ =
                                            respond_short_circuit(session, status, &body, headers)
                                                .await;
                                        return Ok(true);
                                    }
                                    Err(e) => {
                                        error!(
                                            "补漏前置插件 [{}] 执行异常: {:?}",
                                            plugin.name(),
                                            e
                                        );
                                        let route_id = ctx.route_id();
                                        let method = session.req_header().method.as_str();
                                        record_request(route_id, method, 500);
                                        ctx.short_circuited = true;
                                        let err_json = GatewayErrorResponse::new_json(
                                            None,
                                            "Internal Server Error",
                                            &format!("插件执行异常: {:?}", e),
                                        );
                                        let _ =
                                            respond_short_circuit(session, 500, &err_json, None)
                                                .await;
                                        return Ok(true);
                                    }
                                }
                            }
                        }
                    }
                    return Ok(false);
                }
                warn!("请求匹配失败 uri: {}", request_uri);
                // 可观测性:404 计入路由未命中与请求总数,标记短路以去重 logging
                metrics::ROUTE_MATCH_FAILURES.inc();
                let method = session.req_header().method.as_str();
                record_request("unmatched", method, 404);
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

        // == MCP 协议层分流 ==
        // 命中 MCP 路由时委托 galax-mcp 处理:控制面(initialize/tools/list 等)短路返回,
        // 数据面(tools/call)填充 ctx.mcp 后 fall through 到插件链与转发(设计文档 §6)。
        if matches!(route.target, UpstreamTarget::Mcp)
            && self.handle_mcp_request(session, ctx).await?
        {
            return Ok(true);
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
                        record_request(route_id, method, status);
                        ctx.short_circuited = true;
                        let _ = respond_short_circuit(session, status, &body, headers).await;
                        return Ok(true); // 中断后续流程
                    }
                    Err(e) => {
                        error!("前置插件 [{}] 执行异常: {:?}", plugin.name(), e);
                        // 可观测性:插件异常计 500
                        let route_id = ctx.route_id();
                        let method = session.req_header().method.as_str();
                        record_request(route_id, method, 500);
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
        // MCP 数据面:响应体会被 response_body_filter 转换为 JSON-RPC,长度变化,
        // 移除上游 Content-Length 改用 chunked 编码,避免长度不匹配(设计文档 §6.3 第 7 步)。
        // SSE 数据面另将状态码改为 202(POST 回 202,响应经 SSE 流下发,设计文档 §5.3)。
        if let Some(mcp) = ctx.mcp.as_mut() {
            if let Some(ct) = upstream_response
                .headers
                .get("Content-Type")
                .and_then(|v| v.to_str().ok())
            {
                mcp.upstream_content_type = Some(ct.to_string());
            }
            if mcp.session_id.is_some() {
                let _ = upstream_response.set_status(202);
            } else {
                let _ = upstream_response.set_status(200);
            }
            upstream_response.remove_header(&CONTENT_LENGTH);
            let _ = upstream_response.insert_header(TRANSFER_ENCODING, "chunked");
        }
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
                record_request(route, method, status);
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
        let target_service = if let Some(mcp) = ctx.mcp.as_ref() {
            mcp.upstream_service
                .clone()
                .unwrap_or_else(|| "mcp".to_string())
        } else {
            ctx.matched_route
                .as_ref()
                .map(|r| match &r.target {
                    UpstreamTarget::LoadBalance { service_name, .. } => service_name.clone(),
                    UpstreamTarget::Direct { host, .. } => host.clone(),
                    UpstreamTarget::Mcp => "mcp".to_string(),
                })
                .unwrap_or_else(|| "未知服务".to_string())
        };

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
                        format!("服务 [{}] 当前没有可用的健康节点实例", target_service),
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

        if let Some(mcp) = &ctx.mcp {
            let id = mcp.jsonrpc_request.as_ref().and_then(|r| r.id.clone());
            let err = galax_mcp::JsonRpcError::new(
                id,
                galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
                err_msg.clone(),
            );
            if let Some(ref sid) = mcp.session_id {
                self.sse_push(&self.session_registry, sid, &err);
                let _ = respond_short_circuit(session, 202, "", None).await;
            } else {
                let err_body = serde_json::to_string(&err).unwrap_or_default();
                let _ = respond_short_circuit(session, 200, &err_body, None).await;
            }
        } else {
            let err_body =
                GatewayErrorResponse::new_json(Some(err_code), "Gateway Error", &err_msg);
            let _ = respond_short_circuit(session, status_code, &err_body, None).await;
        };

        pingora::proxy::FailToProxy {
            error_code: status_code,
            can_reuse_downstream: false,
        }
    }

    /// 请求体过滤:MCP 数据面用 tools/call 转换出的请求体替换下游原始 body(设计文档 §6.3 第 4 步)。
    ///
    /// 普通流量(`ctx.mcp` 为 `None`)透传,不影响现有行为。
    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        _end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        if let Some(mcp) = &mut ctx.mcp {
            // take():首次调用发出转换后的 body,后续块丢弃,避免重复发送
            *body = mcp.rewritten_body.take();
        }
        Ok(())
    }

    /// 上游请求过滤:MCP 数据面按改写后请求体长度设置 Content-Length(设计文档 §6.3 第 6 步)。
    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut pingora::http::RequestHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        if let Some(mcp) = &ctx.mcp {
            if let Some(len) = mcp.new_body_len {
                upstream_request.insert_header("Content-Length", len.to_string())?;
                upstream_request.remove_header(&TRANSFER_ENCODING);
            }
            // 设置 Header 位置参数(由 arguments 提取的动态请求头)
            if let Some(headers) = &mcp.rewritten_headers {
                for (k, v) in headers {
                    upstream_request.insert_header(k.clone(), v.clone())?;
                }
            }
        }
        Ok(())
    }

    /// 响应体过滤:MCP 数据面逐块缓冲上游响应体,end_of_stream 时转为 JSON-RPC(设计文档 §6.3 第 7 步)。
    ///
    /// 普通流量透传。MCP 转换期间(`end_of_stream` 未到)暂不下发,累积完整后再一次性返回。
    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Option<Duration>> {
        if ctx.mcp.is_some() {
            let status = ctx.upstream_status.unwrap_or(200);
            let start = ctx.request_start;
            if let Some(mcp) = &mut ctx.mcp {
                if let Some(b) = body {
                    let truncated = mcp.body_truncated;
                    let buf_len = mcp.upstream_body.as_ref().map_or(0, Vec::len);
                    if !truncated && buf_len + b.len() <= MCP_RESPONSE_BUFFER_LIMIT {
                        mcp.upstream_body
                            .get_or_insert_with(Vec::new)
                            .extend_from_slice(&b[..]);
                    } else {
                        // 超过缓冲上限,标记截断并丢弃后续,防 OOM(设计文档 §9)
                        mcp.body_truncated = true;
                    }
                }
                if end_of_stream {
                    let body_bytes = mcp.upstream_body.take().unwrap_or_default();
                    // 打点工具调用计数与耗时(设计文档 §12.1)
                    let svc = mcp.service_name.as_deref().unwrap_or("aggregate");
                    let tool = mcp.invoked_tool.as_deref().unwrap_or("unknown");
                    let status_label = if (200..300).contains(&status) {
                        "success"
                    } else {
                        "failure"
                    };
                    metrics::MCP_TOOL_CALLS
                        .with_label_values(&[svc, tool, status_label])
                        .inc();
                    if let Some(start) = start {
                        metrics::MCP_TOOL_CALL_DURATION
                            .with_label_values(&[svc, tool])
                            .observe(start.elapsed().as_secs_f64());
                    }
                    let id = mcp.jsonrpc_request.as_ref().and_then(|r| r.id.clone());
                    let resp = if mcp.body_truncated {
                        galax_mcp::JsonRpcResponse::new(
                            id,
                            serde_json::json!({
                                "content": [{ "type": "text", "text": "上游响应超过缓冲上限(16MB),已截断" }],
                                "isError": true,
                            }),
                        )
                    } else {
                        galax_mcp::ResponseBuilder::build_tool_call_response(
                            id,
                            status,
                            &body_bytes,
                            mcp.upstream_content_type.as_deref(),
                        )
                    };
                    let resp_json = serde_json::to_string(&resp).unwrap_or_default();
                    if let Some(sid) = mcp.session_id.as_ref() {
                        // SSE 数据面:响应推送到对应 SSE 流,POST body 置空(设计文档 §5.3)
                        let event = galax_mcp::SseEvent::new_event(sid, "message", &resp_json);
                        if let Some(tx) = self.session_registry.get(sid) {
                            // try_send 同步入站,forwarder 顺序转发到 SSE 流(问题 8)
                            if let Err(e) = tx.try_send(event) {
                                match e {
                                    tokio::sync::mpsc::error::TrySendError::Full(event) => {
                                        warn!(
                                            "SSE 数据面会话 [{}] 通道积压已满，转为异步后台排队发送",
                                            sid
                                        );
                                        let sid_clone = sid.clone();
                                        tokio::spawn(async move {
                                            if let Err(err) = tx.send(event).await {
                                                error!(
                                                    "SSE 会话 [{}] 异步推送失败, 通道已关闭: {err}",
                                                    sid_clone
                                                );
                                            }
                                        });
                                    }
                                    tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                                        warn!("SSE 数据面会话 [{}] 通道已关闭，推送取消", sid);
                                    }
                                }
                            }
                        }
                        *body = None;
                    } else {
                        // Streamable 数据面:响应写回 POST body
                        *body = Some(bytes::Bytes::from(resp_json));
                    }
                } else {
                    *body = None;
                }
            }
        }
        Ok(None)
    }
}

struct SseSessionGuard<'a> {
    session_id: String,
    session_registry: &'a galax_mcp::SessionRegistry,
}

impl<'a> Drop for SseSessionGuard<'a> {
    fn drop(&mut self) {
        metrics::MCP_ACTIVE_SESSIONS
            .with_label_values(&["sse"])
            .dec();
        self.session_registry.remove(&self.session_id);
    }
}

impl Gateway {
    /// 处理 MCP 请求:控制面短路返回,数据面填充 ctx.mcp 后返回 false 继续转发。
    ///
    /// 支持 JSON-RPC over Streamable HTTP 与 SSE 会话。
    async fn handle_mcp_request(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<bool> {
        let mcp_registry = self.state.load().mcp_registry.clone();
        let session_registry = self.session_registry.clone();
        let base = self.base_config.load();
        let prefix = base.mcp.path_prefix.clone();
        let mode = base.mcp.sse_endpoint_mode;

        let path = session.req_header().uri.path().to_string();
        let method = session.req_header().method.clone();

        let custom_paths: Vec<(String, Option<String>)> = base
            .mcp_services
            .iter()
            .map(|s| (s.id.clone(), s.base_path.clone()))
            .collect();
        drop(base);

        let endpoint = galax_mcp::match_endpoint_custom(&path, &prefix, &custom_paths);

        let service_name = match &endpoint {
            galax_mcp::EndpointMatch::StreamableHttp { service_name }
            | galax_mcp::EndpointMatch::Sse { service_name }
            | galax_mcp::EndpointMatch::Messages { service_name } => service_name.clone(),
            galax_mcp::EndpointMatch::NoMatch => {
                let err = GatewayErrorResponse::new_json(None, "Not Found", "MCP 端点不匹配");
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 404, &err, None).await;
                return Ok(true);
            }
        };

        match (method, &endpoint) {
            (http::Method::POST, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                self.handle_streamable_post(session, ctx, &mcp_registry, service_name)
                    .await
            }
            (http::Method::GET, galax_mcp::EndpointMatch::Sse { .. }) => {
                self.handle_sse_get(session, ctx, &session_registry, &prefix, mode, service_name)
                    .await
            }
            (http::Method::POST, galax_mcp::EndpointMatch::Sse { .. })
            | (http::Method::POST, galax_mcp::EndpointMatch::Messages { .. }) => {
                self.handle_sse_post(session, ctx, &mcp_registry, &session_registry, service_name)
                    .await
            }
            (http::Method::GET, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                // Streamable HTTP GET: 同样建立 SSE 长连接以接收服务端推送 (问题 4)
                self.handle_sse_get(session, ctx, &session_registry, &prefix, mode, service_name)
                    .await
            }
            _ => {
                let err = GatewayErrorResponse::new_json(
                    None,
                    "Method Not Allowed",
                    "该 MCP 端点不支持此 HTTP 方法",
                );
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 405, &err, None).await;
                Ok(true)
            }
        }
    }

    /// Streamable HTTP POST:同步 dispatch,控制面短路返回,数据面转发(设计文档 §5.1、§6.2)。
    async fn handle_streamable_post(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        mcp_registry: &galax_mcp::McpRegistry,
        service_name: Option<String>,
    ) -> pingora::Result<bool> {
        let (request, mut mcp_ctx) =
            match self.read_jsonrpc(session, ctx, service_name, None).await? {
                Some(v) => v,
                None => return Ok(true),
            };
        let outcome = galax_mcp::MethodDispatcher::dispatch(mcp_registry, &mut mcp_ctx, &request);
        metrics::MCP_REQUESTS
            .with_label_values(&[
                mcp_ctx.service_name.as_deref().unwrap_or("aggregate"),
                &request.method,
                "streamable",
            ])
            .inc();
        match outcome {
            galax_mcp::DispatchOutcome::Response(resp) => {
                let body = serde_json::to_string(&resp).unwrap_or_default();
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 200, &body, None).await;
                Ok(true)
            }
            galax_mcp::DispatchOutcome::Error(err) => {
                let body = serde_json::to_string(&err).unwrap_or_default();
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 200, &body, None).await;
                Ok(true)
            }
            galax_mcp::DispatchOutcome::Accepted => {
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 202, "", None).await;
                Ok(true)
            }
            galax_mcp::DispatchOutcome::Forward => {
                if let Some(m) = &mcp_ctx.rewritten_method {
                    session.req_header_mut().set_method(m.clone());
                }
                if let Some(u) = &mcp_ctx.rewritten_uri {
                    if let Ok(uri) = u.parse::<http::Uri>() {
                        session.req_header_mut().set_uri(uri);
                    }
                }
                ctx.mcp = Some(mcp_ctx);
                Ok(false)
            }
        }
    }

    /// SSE GET:建立 SSE 长连接,下发 endpoint 事件后循环推送(设计文档 §5.4、§10.1)。
    async fn handle_sse_get(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        session_registry: &galax_mcp::SessionRegistry,
        prefix: &str,
        mode: galax_mcp::SseEndpointMode,
        service_name: Option<String>,
    ) -> pingora::Result<bool> {
        use http::header::{CACHE_CONTROL, CONTENT_TYPE};
        // 写 SSE 响应头
        let mut resp = ResponseHeader::build(200, Some(2))
            .map_err(|_| pingora::Error::new_str("SseHeaderBuildError"))?;
        resp.insert_header(CONTENT_TYPE, "text/event-stream")
            .map_err(|_| pingora::Error::new_str("SseHeaderError"))?;
        resp.insert_header(CACHE_CONTROL, "no-cache")
            .map_err(|_| pingora::Error::new_str("SseHeaderError"))?;
        session
            .write_response_header(Box::new(resp), false)
            .await
            .map_err(|_| pingora::Error::new_str("SseWriteError"))?;

        // 创建会话,下发 endpoint 事件
        let (session_id, mut rx) = session_registry.create();
        metrics::MCP_ACTIVE_SESSIONS
            .with_label_values(&["sse"])
            .inc();

        // 创建 Guard 以防止 Future 取消造成的会话泄露 (问题 9)
        let _guard = SseSessionGuard {
            session_id: session_id.clone(),
            session_registry,
        };

        let endpoint_url = galax_mcp::transport::sse::build_message_endpoint(
            prefix,
            service_name.as_deref(),
            &session_id,
            mode,
        );
        let endpoint_event = galax_mcp::SseEvent::new_event(&session_id, "endpoint", &endpoint_url);
        if session
            .write_response_body(Some(bytes::Bytes::from(endpoint_event.to_bytes())), false)
            .await
            .is_err()
        {
            return Ok(true);
        }
        ctx.short_circuited = true;

        // 循环读取会话事件并推送,定时下发心跳注释帧维持连接,并保持 30 分钟空闲超时检测 (问题 2)
        const SSE_PING_INTERVAL: Duration = Duration::from_secs(15);
        let mut last_active = std::time::Instant::now();

        loop {
            match tokio::time::timeout(SSE_PING_INTERVAL, rx.recv()).await {
                Ok(Some(event)) => {
                    last_active = std::time::Instant::now();
                    if session
                        .write_response_body(Some(bytes::Bytes::from(event.to_bytes())), false)
                        .await
                        .is_err()
                    {
                        break; // 客户端断开
                    }
                }
                Ok(None) => {
                    break; // 通道关闭，正常退出
                }
                Err(_) => {
                    // 15 秒超时未收到事件，发送 SSE 注释心跳包保活
                    if session
                        .write_response_body(Some(bytes::Bytes::from(":\r\n\r\n")), false)
                        .await
                        .is_err()
                    {
                        break; // 客户端断开
                    }
                    // 检查 30 分钟无数据空闲超时
                    if last_active.elapsed() > SSE_IDLE_TIMEOUT {
                        info!(
                            "SSE 会话 [{}] 超过 30 分钟无数据交互，自动关闭清理",
                            session_id
                        );
                        break;
                    }
                }
            }
        }
        Ok(true)
    }

    /// SSE 消息 POST:回 202,响应经 SSE 流异步下发(设计文档 §5.3、§5.4)。
    ///
    /// 控制面(initialize/tools/list 等)立即推 SSE + 回 202;数据面(tools/call)
    /// 填充 ctx.mcp(含 session_id)后继续转发,上游响应经 response_body_filter 推 SSE。
    async fn handle_sse_post(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        mcp_registry: &galax_mcp::McpRegistry,
        session_registry: &galax_mcp::SessionRegistry,
        service_name: Option<String>,
    ) -> pingora::Result<bool> {
        // 提取并校验 session_id
        let session_id = session.req_header().uri.query().and_then(|q| {
            q.split('&')
                .find_map(|p| p.strip_prefix("session_id=").map(|s| s.to_string()))
        });
        let session_id = match session_id {
            Some(id) => id,
            None => {
                let err = GatewayErrorResponse::new_json(
                    None,
                    "Bad Request",
                    "SSE 消息端点缺少 session_id",
                );
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 400, &err, None).await;
                return Ok(true);
            }
        };
        if session_registry.get(&session_id).is_none() {
            let err = GatewayErrorResponse::new_json(None, "Not Found", "SSE 会话不存在或已过期");
            ctx.short_circuited = true;
            let _ = respond_short_circuit(session, 404, &err, None).await;
            return Ok(true);
        }

        let (request, mut mcp_ctx) = match self
            .read_jsonrpc(session, ctx, service_name, Some(&session_id))
            .await?
        {
            Some(v) => v,
            None => return Ok(true),
        };
        let outcome = galax_mcp::MethodDispatcher::dispatch(mcp_registry, &mut mcp_ctx, &request);
        metrics::MCP_REQUESTS
            .with_label_values(&[
                mcp_ctx.service_name.as_deref().unwrap_or("aggregate"),
                &request.method,
                "sse",
            ])
            .inc();

        match outcome {
            galax_mcp::DispatchOutcome::Response(resp) => {
                self.sse_push(session_registry, &session_id, &resp);
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 202, "", None).await;
                Ok(true)
            }
            galax_mcp::DispatchOutcome::Error(err) => {
                self.sse_push(session_registry, &session_id, &err);
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 202, "", None).await;
                Ok(true)
            }
            galax_mcp::DispatchOutcome::Accepted => {
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 202, "", None).await;
                Ok(true)
            }
            galax_mcp::DispatchOutcome::Forward => {
                // tools/call 数据面:改写 method/uri,带 session_id 继续转发,
                // 上游响应由 response_body_filter 转 JSON-RPC 后推 SSE 流
                if let Some(m) = &mcp_ctx.rewritten_method {
                    session.req_header_mut().set_method(m.clone());
                }
                if let Some(u) = &mcp_ctx.rewritten_uri {
                    if let Ok(uri) = u.parse::<http::Uri>() {
                        session.req_header_mut().set_uri(uri);
                    }
                }
                ctx.mcp = Some(mcp_ctx);
                Ok(false)
            }
        }
    }

    /// 读取并解析 JSON-RPC 请求体,构造 McpCtx。错误时短路返回,返回 `None`。
    async fn read_jsonrpc(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        service_name: Option<String>,
        session_id: Option<&str>,
    ) -> pingora::Result<Option<(galax_mcp::JsonRpcRequest, galax_mcp::McpCtx)>> {
        session.downstream_session.enable_retry_buffering();
        let mut body_bytes = bytes::BytesMut::new();
        loop {
            let chunk = session
                .downstream_session
                .read_request_body()
                .await
                .map_err(|e| {
                    pingora::Error::because(pingora::ErrorType::ReadError, "读取 MCP 请求体失败", e)
                })?;
            match chunk {
                Some(b) => {
                    if !b.is_empty() {
                        body_bytes.extend_from_slice(&b);
                    }
                }
                None => break,
            }
        }

        if body_bytes.is_empty() {
            let err = GatewayErrorResponse::new_json(None, "Bad Request", "MCP 请求体为空");
            ctx.short_circuited = true;
            let _ = respond_short_circuit(session, 400, &err, None).await;
            return Ok(None);
        }

        let request: galax_mcp::JsonRpcRequest = match serde_json::from_slice(&body_bytes) {
            Ok(r) => r,
            Err(e) => {
                let is_batch =
                    body_bytes.iter().find(|&&c| !c.is_ascii_whitespace()) == Some(&b'[');
                let (code, msg) = if is_batch {
                    (
                        galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
                        "暂不支持 JSON-RPC 批量(Batch)请求".to_string(),
                    )
                } else {
                    (
                        galax_mcp::jsonrpc::error_code::PARSE_ERROR,
                        format!("JSON-RPC 解析失败: {e}"),
                    )
                };
                let err_resp = galax_mcp::JsonRpcError::new(None, code, msg);
                let body = serde_json::to_string(&err_resp).unwrap_or_default();
                ctx.short_circuited = true;
                let _ = respond_short_circuit(session, 200, &body, None).await;
                return Ok(None);
            }
        };
        let mcp_ctx = galax_mcp::McpCtx {
            service_name,
            session_id: session_id.map(|s| s.to_string()),
            ..Default::default()
        };
        Ok(Some((request, mcp_ctx)))
    }

    /// 将 JSON-RPC 响应/错误推送到指定 SSE 会话的事件流。
    fn sse_push<T: serde::Serialize>(
        &self,
        session_registry: &galax_mcp::SessionRegistry,
        session_id: &str,
        payload: &T,
    ) {
        let data = serde_json::to_string(payload).unwrap_or_default();
        let event = galax_mcp::SseEvent::new_event(session_id, "message", &data);
        if let Some(tx) = session_registry.get(session_id) {
            // try_send 同步入站(替代 spawn 异步 send),由 per-session forwarder 单生产者
            // 顺序转发到 SSE 流,消除独立 task 调度导致的乱序(问题 8)。满时告警并丢弃。
            if let Err(e) = tx.try_send(event) {
                match e {
                    tokio::sync::mpsc::error::TrySendError::Full(event) => {
                        warn!(
                            "SSE 会话 [{}] 通道积压已满，转为异步后台排队发送",
                            session_id
                        );
                        tokio::spawn(async move {
                            if let Err(err) = tx.send(event).await {
                                error!("SSE 会话 异步推送失败, 通道已关闭: {err}");
                            }
                        });
                    }
                    tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                        warn!("SSE 会话 [{}] 通道已关闭，推送取消", session_id);
                    }
                }
            }
        }
    }

    async fn select_lb_peer(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        service_name: &str,
        is_tls: bool,
        protocol: galax_config::UpstreamProtocol,
    ) -> pingora::Result<(String, u16, String, galax_config::UpstreamProtocol)> {
        // 负载均衡模式：从微服务名称中解析
        let lb = self
            .lb_registry
            .get_or_create_load_balancer(service_name)
            .await
            .map_err(|_| pingora::Error::new_str("LoadBalancerError"))?;

        // 1. 获取当前所有可用的物理服务实例 (Arc 指针，零拷贝)
        let healthy_instances = lb.get_healthy_instances();

        // 2. 驱动负载均衡器实例过滤器，允许插件在此阶段筛选/排序实例
        let plugins = ctx.plugins.clone(); // 克隆 Arc 指针以避免后续 &mut ctx 的借用冲突
        let chosen_instance = match plugins.as_deref().filter(|p| !p.is_empty()) {
            Some(plugins) => {
                let mut instances = (*healthy_instances).clone();
                for plugin in plugins.iter() {
                    if let Err(e) = plugin
                        .upstream_peer_filter(session, &mut instances, ctx)
                        .await
                    {
                        error!("插件 [{}] 执行失败: {:?}", plugin.name(), e);
                    }
                }
                if instances.is_empty() {
                    return Err(pingora::Error::new_str("NoAvailableInstance"));
                }
                lb.choose(&instances)
            }
            None => {
                if healthy_instances.is_empty() {
                    return Err(pingora::Error::new_str("NoAvailableInstance"));
                }
                lb.choose(&healthy_instances)
            }
        };

        // 3. 调用无状态/纯策略算法进行决策
        let instance = chosen_instance.ok_or_else(|| {
            error!("服务 [{}] 无可用实例", service_name);
            pingora::Error::new_str("NoAvailableInstance")
        })?;

        info!(
            "成功挑选微服务 [{}] 后端实例: {}:{}",
            service_name, instance.ip, instance.port
        );

        let sni = if is_tls {
            service_name.to_string()
        } else {
            String::new()
        };

        // 递增活跃连接数（用于最少连接数算法）
        instance
            .active_conns
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ctx.target_instance = Some(instance.clone()); // 仅克隆 Arc 指针

        Ok((instance.ip.clone(), instance.port, sni, protocol))
    }

    async fn resolve_direct_peer(
        &self,
        host: &str,
        is_tls: bool,
        protocol: galax_config::UpstreamProtocol,
    ) -> pingora::Result<(String, u16, String, galax_config::UpstreamProtocol)> {
        // 静态直连模式:支持 host:port、[IPv6]:port、纯 host(默认端口)。
        // 解析分两路,避免阻塞 tokio worker 线程:
        //  - IP 字面量(IPv4/IPv6):SocketAddr::from_str 直接构造,零 DNS、零阻塞;
        //  - 域名:tokio::net::lookup_host 异步解析(spawn_blocking 兜底,不阻塞 worker)。
        // 注:不能把域名直接交给 HttpPeer——其 new() 内部会同步 to_socket_addrs(),
        //     仍会阻塞 worker,故必须在此预先解析为 IP。
        let default_port: u16 = if is_tls { 443 } else { 80 };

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

        Ok((
            socket_addr.ip().to_string(),
            socket_addr.port(),
            sni,
            protocol,
        ))
    }
    /// 对 HttpPeer 统一应用 ALPN、超时和 TCP Keepalive 配置。
    ///
    /// 将 upstream_peer 中原本分散的 5 个 peer.options.* 赋值与 H2 ALPN 设置
    /// 收敛到此处，避免调用侧重复传递 self.global_* 字段。
    fn apply_peer_options(
        &self,
        peer: &mut HttpPeer,
        protocol: galax_config::UpstreamProtocol,
        route: &Route,
    ) {
        let dynamic_config = self.base_config.load();
        let service_config = match &route.target {
            UpstreamTarget::LoadBalance { service_name, .. } => {
                dynamic_config.services.get(service_name)
            }
            _ => None,
        };
        let service_timeout = service_config.and_then(|s| s.timeout.as_ref());
        let route_timeout = route.timeout.as_ref();
        let is_ws = route.target.is_ws();

        if protocol == galax_config::UpstreamProtocol::Http2 {
            peer.options.alpn = pingora::protocols::tls::ALPN::H2;
        }

        peer.options.connection_timeout = Some(resolve_connect_timeout(
            route_timeout,
            service_timeout,
            self.global_connect_timeout,
        ));
        peer.options.read_timeout = Some(resolve_read_timeout(
            route_timeout,
            service_timeout,
            self.global_read_timeout,
            is_ws,
        ));
        peer.options.write_timeout = Some(resolve_write_timeout(
            route_timeout,
            service_timeout,
            self.global_write_timeout,
            is_ws,
        ));
        peer.options.idle_timeout = resolve_idle_timeout(
            route_timeout,
            service_timeout,
            self.global_idle_timeout,
            is_ws,
        );
        peer.options.tcp_keepalive = resolve_tcp_keepalive(
            route_timeout,
            service_timeout,
            self.global_tcp_keepalive_idle,
            self.global_tcp_keepalive_interval,
            self.global_tcp_keepalive_count,
        );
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
        segments.drain(..count);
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
fn resolve_connect_timeout(
    route_timeout: Option<&TimeoutConfig>,
    service_timeout: Option<&TimeoutConfig>,
    global: Option<Duration>,
) -> Duration {
    const CONNECT_DEFAULT: Duration = Duration::from_secs(5);
    resolve_timeout_base(route_timeout, service_timeout, global, |t| t.connect)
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
    resolve_timeout_base(route_timeout, service_timeout, global, |t| t.read).unwrap_or(if is_ws {
        WS_DEFAULT
    } else {
        HTTP_DEFAULT
    })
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
    resolve_timeout_base(route_timeout, service_timeout, global, |t| t.write).unwrap_or(if is_ws {
        WS_DEFAULT
    } else {
        HTTP_DEFAULT
    })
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
    let timeout = resolve_timeout_base(route_timeout, service_timeout, global, |t| t.idle)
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
