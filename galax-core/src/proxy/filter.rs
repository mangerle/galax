use std::sync::Arc;
use std::time::{Duration, Instant};

use log::{debug, error};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;

use galax_plugin::{GatewayCtx, GatewayPlugin, PluginAction};
use galax_router::UpstreamTarget;

use super::timeout::{record_request, rewrite_path};
use crate::engine::{self, Gateway};
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::mcp;
use crate::metrics;

/// 插件短路统一记账:补记 `PLUGIN_SHORT_CIRCUITS` 指标与 `REQUESTS` 计数。
///
/// 请求在 request_filter / 请求体 / 响应体阶段被插件短路时,`handle_logging`
/// 对 `short_circuited` 请求跳过 `REQUESTS` 计数,故每个短路点必须手动补记,
/// 否则这些拦截在监控中完全不可见。短路点共 3 处(run_request_plugins /
/// handle_request_body_filter / handle_response_body_filter),旧实现各写一份
/// 相同样板(route_id + method + itoa 状态码 + 两处指标递增),收敛于此单一实现,
/// 避免后续新增短路点时漏记或口径分叉。
fn record_plugin_short_circuit(
    ctx: &GatewayCtx,
    session: &Session,
    plugin: &dyn GatewayPlugin,
    status: u16,
) {
    let route_id = ctx.route_id();
    let method = session.req_header().method.as_str();
    let status_str = super::timeout::metric_status_label(status);
    metrics::PLUGIN_SHORT_CIRCUITS
        .with_label_values(&[route_id, plugin.name(), status_str])
        .inc();
    record_request(route_id, method, status);
}

impl Gateway {
    pub(crate) async fn handle_early_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        ctx.request_start = Some(Instant::now());
        metrics::ACTIVE_REQUESTS.inc();

        // 1. 提取或生成全链路唯一请求 ID（优先使用客户端传入的请求头，不存在则生成短 UUID）
        let req_id = session
            .req_header()
            .headers
            .get("x-request-id")
            .or_else(|| session.req_header().headers.get("x-trace-id"))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("req-{}", uuid::Uuid::new_v4().simple()));
        ctx.request_id = req_id;

        // 2. 提取客户端真实 IP 地址
        let client_ip = session
            .client_addr()
            .and_then(|addr| addr.as_inet())
            .map(|inet| inet.ip().to_string())
            .or_else(|| {
                session
                    .req_header()
                    .headers
                    .get("x-forwarded-for")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.split(',').next())
                    .map(|s| s.trim().to_string())
            })
            .unwrap_or_else(|| "-".to_string());
        ctx.client_ip = Some(client_ip);

        let headers = &session.req_header().headers;
        ctx.has_auth_credentials = headers.contains_key(http::header::AUTHORIZATION)
            || headers.contains_key(http::header::COOKIE);
        Ok(())
    }

    pub(crate) async fn handle_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<bool> {
        // 路径规范化防护 (SEC-1):
        // 遵循 RFC 3986 消除点段（/../、/./）与多重斜杠，防止路径遍历绕过路由匹配与鉴权插件。
        let raw_path = session.req_header().uri.path();
        let normalized = galax_common::url_util::normalize_path(raw_path);
        if normalized != raw_path {
            let mut parts = session.req_header().uri.clone().into_parts();
            let new_pq_str =
                if let Some(query) = parts.path_and_query.as_ref().and_then(|pq| pq.query()) {
                    format!("{}?{}", normalized, query)
                } else {
                    normalized
                };
            let pq: http::uri::PathAndQuery = match new_pq_str.parse() {
                Ok(pq) => pq,
                Err(e) => {
                    log::warn!("路径规范化后解析 PathAndQuery 失败: {:?}", e);
                    let err = GatewayErrorResponse::new_json(
                        None,
                        "Bad Request",
                        "请求 URI 路径非法或无法规范化",
                    );
                    ctx.short_circuited = true;
                    record_request("invalid_uri", session.req_header().method.as_str(), 400);
                    let _ = respond_short_circuit(session, 400, &err, None).await;
                    return Ok(true);
                }
            };
            parts.path_and_query = Some(pq);
            let new_uri = match http::Uri::from_parts(parts) {
                Ok(u) => u,
                Err(e) => {
                    log::warn!("路径规范化后重组 URI 失败: {:?}", e);
                    let err = GatewayErrorResponse::new_json(
                        None,
                        "Bad Request",
                        "请求 URI 路径非法或无法规范化",
                    );
                    ctx.short_circuited = true;
                    record_request("invalid_uri", session.req_header().method.as_str(), 400);
                    let _ = respond_short_circuit(session, 400, &err, None).await;
                    return Ok(true);
                }
            };
            session.req_header_mut().set_uri(new_uri);
        }

        // 作用域内快照加载并匹配路由与提取插件，立即释放 Guard，避免跨 await 持有 Guard pin 住旧 state
        let (matched_info, is_mcp, plugins) = {
            let state = self.state.load();
            let req_header = session.req_header();
            let path = req_header.uri.path();
            let method = req_header.method.as_str();

            let match_result = state.route_registry.match_route_multi(
                path,
                method,
                req_header.uri.query(),
                |name, cb| {
                    if name.eq_ignore_ascii_case("Host") {
                        // HTTP/2 客户端不发送 host 头:规范将 :authority 伪头解析进
                        // uri 的 authority,HeaderMap 中无 "Host" 键。若不兜底,
                        // 配置了 host 谓词的路由在 h2 流量下永不命中且无任何告警。
                        let mut found = false;
                        for val in req_header.headers.get_all(name) {
                            if let Ok(s) = val.to_str() {
                                found = true;
                                if !cb(s) {
                                    return;
                                }
                            }
                        }
                        if !found {
                            if let Some(h) = req_header.uri.host() {
                                cb(h);
                            }
                        }
                    } else {
                        for val in req_header.headers.get_all(name) {
                            if let Ok(s) = val.to_str() {
                                if !cb(s) {
                                    return;
                                }
                            }
                        }
                    }
                },
            );

            if let Some((route, path_params)) = match_result {
                let plugins = state.plugin_cache.get(&route.id).cloned();
                (Some((route.clone(), path_params)), false, plugins)
            } else {
                let mcp_nonempty = !state.mcp_registry.is_empty();
                let req_path = session.req_header().uri.path();
                let is_mcp = if mcp_nonempty {
                    let prefix = self.base_config.load().mcp.path_prefix.clone();
                    !matches!(
                        galax_mcp::match_endpoint_custom(
                            req_path,
                            &prefix,
                            &state.mcp_custom_paths
                        ),
                        galax_mcp::EndpointMatch::NoMatch
                    )
                } else {
                    false
                };

                if is_mcp {
                    let mcp_route = state
                        .route_registry
                        .routes()
                        .get(engine::MCP_ROUTE_ID)
                        .cloned();
                    let plugins = mcp_route
                        .as_ref()
                        .and_then(|r| state.plugin_cache.get(&r.id).cloned());
                    (mcp_route.map(|r| (r, Vec::new())), true, plugins)
                } else {
                    (None, false, None)
                }
            }
        };

        let (route, path_params) = match matched_info {
            Some(val) => val,
            None => {
                return if is_mcp {
                    let err =
                        GatewayErrorResponse::new_json(None, "Not Found", "MCP 聚合路由未注册");
                    ctx.short_circuited = true;
                    ctx.upstream_status = Some(404);
                    ctx.short_circuit_plugin = Some("MCP".to_string());
                    ctx.short_circuit_reason = Some("MCP 聚合路由未注册".to_string());
                    // 与其余所有短路点一致:handle_logging 对 short_circuited
                    // 请求跳过 REQUESTS 计数,此处必须手动补记,否则这些请求
                    // 在 galax_requests_total 中完全不可见。
                    record_request(engine::MCP_ROUTE_ID, "MCP", 404);
                    let _ = respond_short_circuit(session, 404, &err, None).await;
                    Ok(true)
                } else {
                    // 仅记录路径,不回显 query 串:query 中可能携带 token 等敏感参数,
                    // 回显会同时进日志文件与 404 响应体。
                    // debug 而非 warn:404 扫描/路径探测会按请求频率刷屏 warn 日志,
                    // 指标(ROUTE_MATCH_FAILURES)已记录失配,日志仅用于按需排查。
                    let path = session.req_header().uri.path();
                    debug!("请求匹配失败 path: {}", path);
                    metrics::ROUTE_MATCH_FAILURES.inc();
                    let method = session.req_header().method.as_str();
                    record_request("unmatched", method, 404);
                    ctx.short_circuited = true;
                    ctx.upstream_status = Some(404);
                    ctx.short_circuit_plugin = Some("Router".to_string());
                    ctx.short_circuit_reason =
                        Some(format!("未匹配到任何路由规则: {}", path));
                    let err_json = GatewayErrorResponse::new_json(
                        None,
                        "Not Found",
                        &format!("请求匹配失败 path: {}", path),
                    );
                    let _ = respond_short_circuit(session, 404, &err_json, None).await;
                    Ok(true)
                };
            }
        };
        ctx.matched_route = Some(route.clone());
        ctx.path_params = path_params;
        ctx.is_websocket = route.target.is_ws();

        debug!(
            "请求已成功匹配到路由 [{}] (目标 URI: {})",
            route.id, route.uri
        );

        // 仅当路由声明了 strip_prefix/strip_index 时才克隆 URI 做改写;
        // 未声明的纯转发路由(绝大多数)零克隆。
        if route.strip_prefix.is_some() || route.strip_index.is_some() {
            // 改写前快照原始路径:签名类插件须基于客户端实际发送的路径验签,
            // 否则 strip 路由上签名必验失败(见 GatewayCtx::original_path)。
            ctx.original_path = Some(session.req_header().uri.path().to_string());
            let uri = session.req_header().uri.clone();
            if let Some(new_path) = rewrite_path(uri.path(), route.strip_prefix, route.strip_index)
            {
                let mut parts = uri.into_parts();
                let new_pq_str =
                    if let Some(query) = parts.path_and_query.as_ref().and_then(|pq| pq.query()) {
                        format!("{}?{}", new_path, query)
                    } else {
                        new_path
                    };
                let pq: http::uri::PathAndQuery = new_pq_str.parse().map_err(|e| {
                    error!("解析内置改写后的 PathAndQuery 失败: {:?}", e);
                    pingora::Error::new_str("UriParseError")
                })?;
                parts.path_and_query = Some(pq);
                let new_uri = http::Uri::from_parts(parts).map_err(|e| {
                    error!("重组内置改写后的 URI 失败: {:?}", e);
                    pingora::Error::new_str("UriParseError")
                })?;
                session.req_header_mut().set_uri(new_uri);
                debug!(
                    "路由 [{}] 内置改写请求 URI 路径成功，当前路径为: {}",
                    route.id,
                    session.req_header().uri.path()
                );
            }
        }

        ctx.upstream_uri = Some(session.req_header().uri.to_string());

        // 插件链执行对 MCP 与普通路由完全一致(MCP 分支的差异仅在链路末尾的
        // 协议适配),旧实现两分支各写一份相同代码,收敛为单一执行点。
        if let Some(plugins) = plugins {
            ctx.plugins = Some(plugins.clone());
            if self.run_request_plugins(session, ctx, &plugins).await? {
                return Ok(true);
            }
        }

        // MCP 路由:插件链之后进入协议适配(聚合入口/JSON-RPC 解析等)。
        // 普通路由到此结束。
        if matches!(route.target, UpstreamTarget::Mcp)
            && mcp::McpProtocolAdapter::handle_mcp_request(self, session, ctx).await?
        {
            return Ok(true);
        }

        Ok(false)
    }

    pub(crate) async fn run_request_plugins(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        plugins: &[Arc<dyn GatewayPlugin>],
    ) -> pingora::Result<bool> {
        for plugin in plugins.iter() {
            match plugin.request_filter(session, ctx).await {
                Ok(PluginAction::Continue) => {}
                Ok(PluginAction::ShortCircuit {
                    status,
                    body,
                    headers,
                    reason,
                }) => {
                    let client_ip = ctx.client_ip.as_deref().unwrap_or("-");
                    let uri_str = session.req_header().uri.to_string();
                    let method = session.req_header().method.as_str();
                    let reason_str = reason.as_deref().unwrap_or("已触发短路拦截");
                    log::warn!(
                        "[{}] 前置插件 [{}] 拦截请求 [{} {}] | 命中路由:[{}] | 客户端IP:{} | 状态码:{} | 拦截原因: {}",
                        ctx.request_id,
                        plugin.name(),
                        method,
                        uri_str,
                        ctx.route_id(),
                        client_ip,
                        status,
                        reason_str
                    );
                    ctx.short_circuit_plugin = Some(plugin.name().to_string());
                    ctx.short_circuit_reason = reason;
                    ctx.upstream_status = Some(status);
                    record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
                    ctx.short_circuited = true;
                    // MCP 路由上的插件短路(如鉴权 401)同样附加 CORS 头:
                    // 短路路径不经 response_filter,CorsPlugin 执行不到,
                    // 浏览器 MCP 客户端读不到被拦响应(网络错误替代协议错误)。
                    let headers = if ctx
                        .matched_route
                        .as_ref()
                        .is_some_and(|r| matches!(r.target, UpstreamTarget::Mcp))
                    {
                        Some(mcp::control::mcp_cors_headers(headers))
                    } else {
                        headers
                    };
                    let _ = respond_short_circuit(session, status, &body, headers).await;
                    return Ok(true);
                }
                Err(e) => {
                    // 错误详情只进日志,不回显给客户端(可能泄露内部实现细节)
                    error!(
                        "[{}] 前置插件 [{}] 执行异常: {:?}",
                        ctx.request_id,
                        plugin.name(),
                        e
                    );
                    let route_id = ctx.route_id();
                    let method = session.req_header().method.as_str();
                    record_request(route_id, method, 500);
                    ctx.short_circuited = true;
                    ctx.short_circuit_plugin = Some(plugin.name().to_string());
                    ctx.short_circuit_reason = Some(format!("插件执行异常: {:?}", e));
                    ctx.upstream_status = Some(500);
                    let err_json = GatewayErrorResponse::new_json(
                        None,
                        "Internal Server Error",
                        "网关内部插件执行失败",
                    );
                    // 与 ShortCircuit 分支一致:MCP 路由上的插件错误响应同样附加
                    // CORS 头,否则浏览器 MCP 客户端看到的是网络错误而非 500。
                    let headers = if ctx
                        .matched_route
                        .as_ref()
                        .is_some_and(|r| matches!(r.target, UpstreamTarget::Mcp))
                    {
                        Some(mcp::control::mcp_cors_headers(None))
                    } else {
                        None
                    };
                    let _ = respond_short_circuit(session, 500, &err_json, headers).await;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) async fn handle_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        ctx.upstream_status = Some(upstream_response.status.as_u16());
        if let Some(state) = mcp::get_mcp_state(ctx) {
            if let Some(ct) = upstream_response
                .headers
                .get("Content-Type")
                .and_then(|v| v.to_str().ok())
            {
                state.upstream_content_type = Some(ct.to_string());
            }
            mcp::McpProtocolAdapter::handle_response_filter(state, upstream_response);
        }
        if ctx.is_websocket && ctx.upstream_status == Some(101) && !ctx.has_incremented_ws_active {
            metrics::WS_ACTIVE_CONNECTIONS.inc();
            ctx.has_incremented_ws_active = true;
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

    pub(crate) async fn handle_request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        if !mcp::McpProtocolAdapter::is_mcp(ctx) {
            let plugins = ctx.plugins.clone();
            if let Some(plugins) = plugins {
                for plugin in plugins.iter() {
                    match plugin
                        .request_body_filter(session, body, end_of_stream, ctx)
                        .await
                    {
                        Ok(PluginAction::Continue) => {}
                        Ok(PluginAction::ShortCircuit {
                            status,
                            body: sc_body,
                            headers,
                            reason,
                        }) => {
                            ctx.short_circuited = true;
                            ctx.short_circuit_plugin = Some(plugin.name().to_string());
                            ctx.short_circuit_reason = reason;
                            // 与 request_filter 阶段短路一致:手动补记指标与请求计数
                            // (见 record_plugin_short_circuit 注释)。
                            record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
                            let _ = respond_short_circuit(session, status, &sc_body, headers).await;
                            *body = None;
                            // body 阶段短路是通用插件机制(任何插件都可在此短路),
                            // 日志带插件名与状态码,不再硬编码"请求体超过大小限制"
                            // 误导排查(该文案仅适用于 body 大小类插件)。
                            log::warn!(
                                "[{}] 插件 [{}] 在请求体阶段短路 (status={}),已终止请求转发 | 原因: {}",
                                ctx.request_id,
                                plugin.name(),
                                status,
                                ctx.short_circuit_reason.as_deref().unwrap_or("未提供详情")
                            );
                            return Err(pingora::Error::new(pingora::ErrorType::ReadError));
                        }
                        Err(e) => {
                            log::error!(
                                "[{}] 插件 [name={}] 执行 request_body_filter 异常: {:?}",
                                ctx.request_id,
                                plugin.name(),
                                e
                            );
                            ctx.short_circuited = true;
                            ctx.short_circuit_plugin = Some(plugin.name().to_string());
                            ctx.short_circuit_reason = Some(format!("请求体插件执行异常: {:?}", e));
                            record_plugin_short_circuit(ctx, session, plugin.as_ref(), 500);
                            let err_json = GatewayErrorResponse::new_json(
                                None,
                                "Internal Server Error",
                                "网关内部插件请求体处理失败",
                            );
                            let _ = respond_short_circuit(session, 500, &err_json, None).await;
                            *body = None;
                            return Err(pingora::Error::new(pingora::ErrorType::ReadError));
                        }
                    }
                }
            }
        }
        if let Some(state) = mcp::get_mcp_state(ctx) {
            mcp::McpProtocolAdapter::handle_request_body_filter(state, body);
        }
        // 请求体全部读完(含 GET 等无 body 请求的 end_of_stream 回调)时记录
        // 「即将发往上游」的时刻:熔断器等插件的"慢调用"耗时以此为准,剔除
        // 客户端上传请求体(慢客户端大 body 上传不再误判为慢调用)。
        if end_of_stream {
            ctx.upstream_start = Some(Instant::now());
        }
        Ok(())
    }

    pub(crate) async fn handle_upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        // DNS 发现源:用实例 metadata 中的真实域名重写 Host 头,
        // 否则上游收到的 Host 是网关入口地址(如 127.0.0.1:8000),外部服务会拒绝。
        if let Some(inst) = &ctx.target_instance {
            if let Some(domain) = inst.metadata.get("_dns_domain") {
                let _ = upstream_request.insert_header("Host", domain);
            }
        }
        if let Some(state) = mcp::get_mcp_state(ctx) {
            mcp::McpProtocolAdapter::handle_upstream_request_filter(state, upstream_request);
        }
        // 注:upstream_start 不在本钩子打点——pingora 在客户端 body 读取**之前**
        // 调用本钩子,此刻打点仍会混入上传耗时;改在 request_body_filter 的
        // end_of_stream(请求体全部读完)时刻记录,见 handle_request_body_filter。
        Ok(())
    }

    pub(crate) fn handle_response_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Option<Duration>> {
        if !mcp::McpProtocolAdapter::is_mcp(ctx) {
            let plugins = ctx.plugins.clone();
            if let Some(plugins) = plugins {
                for plugin in plugins.iter() {
                    match plugin.response_body_filter(session, body, end_of_stream, ctx) {
                        Ok(PluginAction::Continue) => {}
                        Ok(PluginAction::ShortCircuit { reason, .. }) => {
                            *body = None;
                            ctx.short_circuited = true;
                            ctx.response_body_truncated = true;
                            ctx.short_circuit_plugin = Some(plugin.name().to_string());
                            ctx.short_circuit_reason = reason;
                            // 响应体超限截断同样补记短路指标与请求计数(见 record_plugin_short_circuit)
                            let status = ctx.upstream_status.unwrap_or(502);
                            record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
                            // body 阶段短路是通用插件机制(任何插件都可在此短路),
                            // 日志带插件名与状态码,不再硬编码"响应体超过大小限制"
                            // 误导排查(该文案仅适用于 body 大小类插件,与
                            // request_body_filter 短路日志口径一致)。
                            log::warn!(
                                "[{}] 插件 [{}] 在响应体阶段短路(status={}),已截断响应 | 原因: {}",
                                ctx.request_id,
                                plugin.name(),
                                status,
                                ctx.short_circuit_reason.as_deref().unwrap_or("未提供详情")
                            );
                            return Err(pingora::Error::new(pingora::ErrorType::ReadError));
                        }
                        Err(e) => {
                            log::warn!(
                                "插件 [name={}] 执行 response_body_filter 失败: {:?}",
                                plugin.name(),
                                e
                            )
                        }
                    }
                }
            }
            return Ok(None);
        }

        self.assemble_mcp_response(body, end_of_stream, ctx);
        Ok(None)
    }

    /// MCP 响应组装:缓冲上游体,end_of_stream 时构建 JSON-RPC 响应,
    /// SSE 模式经 session_registry 推送,Streamable 模式写回 body。
    fn assemble_mcp_response(
        &self,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) {
        let limit = self.base_config.load().mcp.response_buffer_limit;
        let status = ctx.upstream_status.unwrap_or(200);
        // 计时以 upstream_start 为准(请求体全部读完、即将发往上游的时刻):
        // 与熔断器"慢调用"语义一致,剔除慢客户端大 body 上传耗时,
        // 否则上传耗时被计为"工具调用耗时"。
        let start = ctx.upstream_start.or(ctx.request_start);

        if let Some(state) = mcp::get_mcp_state(ctx) {
            mcp::McpProtocolAdapter::handle_response_body_filter(state, body, limit);
            if end_of_stream {
                let svc = state.service_name.as_deref().unwrap_or("aggregate");
                let tool = state.invoked_tool.as_deref().unwrap_or("unknown");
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

                // 通知类 tools/call(无 id):转发已完成,但按 JSON-RPC 规范不得回发响应,
                // 直接清空响应体结束(SSE 侧同样不推送)。
                if state.is_notification {
                    *body = None;
                    return;
                }
                let resp = mcp::data::McpDataPlane::build_upstream_response(state, status, limit);
                if state.transport_mode == mcp::TransportMode::Sse {
                    if let Some(ref sid) = state.session_id {
                        if !self.session_registry.push_message(sid, &resp) {
                            crate::metrics::MCP_SSE_DROPPED.inc();
                        }
                    }
                    *body = None;
                } else {
                    let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
                    *body = Some(bytes::Bytes::from(resp_bytes));
                }
            } else {
                *body = None;
            }
        }
    }
}
