use std::sync::Arc;
use std::time::Duration;

use log::{debug, error, info, warn};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;

use galax_plugin::{GatewayCtx, GatewayPlugin};
use galax_router::UpstreamTarget;

use super::timeout::{record_request, rewrite_path};
use crate::engine::{self, Gateway};
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::mcp;
use crate::metrics;

impl Gateway {
    pub(crate) async fn handle_early_request_filter(
        &self,
        _session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        ctx.request_start = Some(std::time::Instant::now());
        metrics::ACTIVE_REQUESTS.inc();
        Ok(())
    }

    pub(crate) async fn handle_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<bool> {
        let state = self.state.load();
        let registry_guard = &state.route_registry;

        let (match_result, request_uri) = {
            let req_header = session.req_header();
            let path = req_header.uri.path();
            let method = req_header.method.as_str();

            let res = registry_guard.match_route(path, method, req_header.uri.query(), |name| {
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

                // 复用函数入口加载的 state 快照,避免重复 atomic load;
                // 同时保证 mcp_registry 与上方 route_registry 取自同一快照,
                // 消除热更新窗口期内的快照不一致。
                let mcp_nonempty = !state.mcp_registry.is_empty();
                let req_path = request_uri.path();
                let is_mcp = mcp_nonempty
                    && !matches!(
                        galax_mcp::match_endpoint_custom(req_path, &prefix, &custom_paths),
                        galax_mcp::EndpointMatch::NoMatch
                    );

                if is_mcp {
                    match state.route_registry.routes().get(engine::MCP_ROUTE_ID) {
                        Some(r) => (r, Vec::new()),
                        None => return Ok(true),
                    }
                } else {
                    warn!("请求匹配失败 uri: {}", request_uri);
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
                    return Ok(true);
                }
            }
        };
        ctx.matched_route = Some(route.clone());
        ctx.path_params = path_params;
        ctx.is_websocket = route.target.is_ws();

        debug!(
            "请求已成功匹配到路由 [{}] (目标 URI: {})",
            route.id, route.uri
        );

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
            debug!(
                "路由 [{}] 内置改写请求 URI 路径成功，当前路径为: {}",
                route.id,
                session.req_header().uri.path()
            );
        }

        if matches!(route.target, UpstreamTarget::Mcp) {
            if let Some(plugins) = state.plugin_cache.get(&route.id) {
                ctx.plugins = Some(plugins.clone());
                if self.run_request_plugins(session, ctx, plugins).await? {
                    return Ok(true);
                }
            }
            if mcp::McpProtocolAdapter::handle_mcp_request(self, session, ctx).await? {
                return Ok(true);
            }
            return Ok(false);
        }

        if let Some(plugins) = state.plugin_cache.get(&route.id) {
            ctx.plugins = Some(plugins.clone());
            if self.run_request_plugins(session, ctx, plugins).await? {
                return Ok(true);
            }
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
                Ok(galax_plugin::PluginAction::Continue) => {}
                Ok(galax_plugin::PluginAction::ShortCircuit {
                    status,
                    body,
                    headers,
                }) => {
                    info!("前置插件 [{}] 拦截了请求并触发了短路", plugin.name());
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
                    return Ok(true);
                }
                Err(e) => {
                    error!("前置插件 [{}] 执行异常: {:?}", plugin.name(), e);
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
                        Ok(galax_plugin::PluginAction::Continue) => {}
                        Ok(galax_plugin::PluginAction::ShortCircuit {
                            status,
                            body: sc_body,
                            headers,
                        }) => {
                            ctx.short_circuited = true;
                            let _ = respond_short_circuit(session, status, &sc_body, headers).await;
                            *body = None;
                            log::warn!("请求体超过大小限制，已终止请求转发");
                            return Err(pingora::Error::new(pingora::ErrorType::ReadError));
                        }
                        Err(e) => {
                            log::warn!(
                                "插件 [name={}] 执行 request_body_filter 失败: {:?}",
                                plugin.name(),
                                e
                            )
                        }
                    }
                }
            }
        }
        if let Some(state) = mcp::get_mcp_state(ctx) {
            mcp::McpProtocolAdapter::handle_request_body_filter(state, body);
        }
        Ok(())
    }

    pub(crate) async fn handle_upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut pingora::http::RequestHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        if let Some(state) = mcp::get_mcp_state(ctx) {
            mcp::McpProtocolAdapter::handle_upstream_request_filter(state, upstream_request);
        }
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
                        Ok(galax_plugin::PluginAction::Continue) => {}
                        Ok(galax_plugin::PluginAction::ShortCircuit { .. }) => {
                            *body = None;
                            ctx.short_circuited = true;
                            log::warn!("响应体超过大小限制，已截断响应");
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
        let start = ctx.request_start;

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

                let resp = mcp::data::McpDataPlane::build_upstream_response(state, status, limit);
                if state.transport_mode == mcp::TransportMode::Sse {
                    if let Some(ref sid) = state.session_id {
                        let data = serde_json::to_string(&resp).unwrap_or_default();
                        let event = galax_mcp::SseEvent::new_event(sid, "message", &data);
                        if let Some(tx) = self.session_registry.get(sid) {
                            if let Err(e) = tx.try_send(event) {
                                match e {
                                    tokio::sync::mpsc::error::TrySendError::Full(_) => {
                                        log::warn!(
                                            "SSE 会话 [{sid}] 通道积压已满,数据面响应已丢弃"
                                        );
                                    }
                                    tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                                        log::warn!(
                                            "SSE 会话 [{sid}] 通道已关闭,数据面响应推送取消"
                                        );
                                    }
                                }
                            }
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
