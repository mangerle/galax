//! MCP(Model Context Protocol) 模块网关运行时适配层。
//!
//! 包含控制面短路处理、数据面 tools/call 双向转换与 SSE 长连接会话管理。

use std::sync::Arc;

use async_trait::async_trait;
use galax_router::RouteEntry;
pub mod control;
pub mod data;
pub mod session;

use crate::ProxyCtx;
use crate::engine::{CompiledRoute, GatewayGeneration, MCP_ROUTE_ID, ProxyEngine};
use crate::metrics::GatewayMetrics;
use crate::proxy::ProxyErrorCode;
use crate::proxy::RequestState;
use crate::proxy::peer::PeerBuildSpec;
use crate::proxy::protocol::{CodecBodyOutput, HybridRouteHandler, StreamCodecSession};
use crate::proxy::short_circuit::respond_decorated_short_circuit;
#[cfg(test)]
use crate::proxy::timeout::PrecomputedPeerPolicy;
use bytes::Bytes;
pub use galax_mcp::{McpCtx, McpUpstreamTarget, TransportMode, parse_mcp_upstream};
#[cfg(test)]
use galax_model::UpstreamProtocol;
use pingora::Result;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;
pub use session::SseSessionGuard;

/// 向当前 SSE 会话推送 JSON-RPC 载荷并在投递失败时累计丢弃指标。
fn push_sse_and_count_drop<T: serde::Serialize>(
    gateway: &crate::ProxyEngine,
    state: &McpCtx,
    payload: &T,
) {
    if let Some(ref sid) = state.session_id
        && !gateway.session_registry().push_message(sid, payload)
    {
        gateway.resources.metrics.mcp_sse_dropped.inc();
    }
}

/// 写回经路由本地响应插件装饰的 MCP 短路响应。
async fn write_mcp_short_circuit(
    session: &mut Session,
    ctx: &mut RequestState,
    status: u16,
    body: impl Into<Bytes>,
) -> Result<()> {
    respond_decorated_short_circuit(session, ctx, status, body, None).await
}

/// 在上游响应结束时记录工具调用次数与耗时指标。
fn record_mcp_tool_metrics(
    gateway: &crate::ProxyEngine,
    state: &McpCtx,
    status: u16,
    start: Option<std::time::Instant>,
) {
    let svc = state.service_name.as_deref().unwrap_or("aggregate");
    let tool = state.invoked_tool.as_deref().unwrap_or("unknown");
    let status_label = if (200..300).contains(&status) {
        "success"
    } else {
        "failure"
    };
    gateway
        .resources
        .metrics
        .mcp_tool_calls
        .with_label_values(&[svc, tool, status_label])
        .inc();
    if let Some(start) = start {
        gateway
            .resources
            .metrics
            .mcp_tool_call_duration
            .with_label_values(&[svc, tool])
            .observe(start.elapsed().as_secs_f64());
    }
}

/// 解析 MCP 上游服务在当前代际预计算的三协议 Peer 策略。
///
/// # 设计原理（Why）
/// MCP `tools/call` 复用服务级超时语义（无路由级覆盖、非 WebSocket），直接读取同代际
/// `PolicySnapshot` 中按服务预编译的 [`PrecomputedPeerPolicy`]，与普通 HTTP 代理共享
/// 同一套四级超时优先级实现，避免在请求热路径重算超时或维护两套易漂移的解析逻辑。
#[cfg(test)]
pub(crate) fn resolve_mcp_peer_policy<'a>(
    generation: &'a GatewayGeneration,
    service_name: &str,
    protocol: UpstreamProtocol,
) -> &'a PrecomputedPeerPolicy {
    generation
        .service_policy_by_name(service_name)
        .map(|policy| policy.peer_policy_for(protocol, false))
        .unwrap_or_else(|| {
            generation
                .default_peer_policies()
                .for_protocol(protocol, false)
        })
}

/// 当常规路由未命中且存在 MCP 端点匹配时，回退至内置 MCP 聚合路由。
pub(crate) fn match_fallback_route(
    state: &GatewayGeneration,
    req_path: &str,
) -> Option<Arc<RouteEntry<CompiledRoute>>> {
    if state.mcp().registry().is_empty() {
        return None;
    }
    let endpoint = state.mcp().match_endpoint(req_path);
    if matches!(endpoint, galax_mcp::EndpointMatch::NoMatch) {
        return None;
    }
    state.route_registry().get_entry(MCP_ROUTE_ID).cloned()
}

/// MCP 路由混合协议处理器（实现开放扩展点 [`HybridRouteHandler`]）。
///
/// 控制面请求（`initialize`/`tools/list`/SSE GET）直接短路返回 `Ok(true)`；
/// `tools/call` 转发请求挂载 [`McpStreamCodecSession`] 后返回 `Ok(false)` 进入流式上游代理。
pub(crate) struct McpRouteHandler;

#[async_trait]
impl HybridRouteHandler for McpRouteHandler {
    fn needs_generation_anchor(&self) -> bool {
        true
    }

    async fn handle(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> Result<bool> {
        control::McpControlPlane::handle_mcp_request(engine, session, ctx).await
    }
}

/// MCP `tools/call` 数据面流式协议会话（实现 [`StreamCodecSession`]，完全与核心上下文解耦）。
pub(crate) struct McpStreamCodecSession {
    state: McpCtx,
}

impl McpStreamCodecSession {
    pub(crate) fn new(state: McpCtx) -> Self {
        Self { state }
    }
}

#[async_trait]
impl StreamCodecSession for McpStreamCodecSession {
    fn target_service_override(&self) -> Option<&str> {
        Some(self.state.upstream_service.as_deref().unwrap_or("mcp"))
    }

    async fn upstream_peer(
        &mut self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut RequestState,
    ) -> Option<Result<Box<HttpPeer>>> {
        Some(McpSessionHandler::on_upstream_peer(&self.state, engine, session, ctx).await)
    }

    fn on_request_body<'a>(
        &'a mut self,
        _metrics: &'a GatewayMetrics,
        _session: &'a mut Session,
        _ctx: &'a mut RequestState,
        body: &'a mut Option<Bytes>,
        _end_of_stream: bool,
    ) -> CodecBodyOutput<'a> {
        data::McpDataPlane::handle_request_body_filter(&mut self.state, body);
        CodecBodyOutput::Ready(Ok(()))
    }

    fn on_upstream_request(&mut self, upstream_request: &mut RequestHeader) {
        data::McpDataPlane::handle_upstream_request_filter(&self.state, upstream_request);
    }

    fn on_response_header(
        &mut self,
        _ctx: &mut RequestState,
        upstream_response: &mut ResponseHeader,
    ) {
        if let Some(ct) = upstream_response
            .headers
            .get("Content-Type")
            .and_then(|v| v.to_str().ok())
        {
            self.state.upstream_content_type = Some(ct.to_string());
        }
        data::McpDataPlane::handle_response_filter(&self.state, upstream_response);
    }

    fn on_response_body(
        &mut self,
        engine: &ProxyEngine,
        ctx: &mut RequestState,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> bool {
        McpSessionHandler::on_response_body_filter(
            &mut self.state,
            engine,
            body,
            end_of_stream,
            ctx,
        );
        false
    }

    async fn on_proxy_error(
        &mut self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut RequestState,
        err_msg: &str,
        responded: bool,
    ) -> Result<bool> {
        McpSessionHandler::on_proxy_error(&self.state, engine, session, ctx, err_msg, responded)
            .await
    }
}

/// MCP 统一会话处理器：集中封装 MCP 路由在代理各生命周期阶段的数据面与错误面逻辑。
pub struct McpSessionHandler;

impl McpSessionHandler {
    /// MCP 数据面 `upstream_peer` 分派：按 `upstream_service` 解析协议/TLS 并选取负载节点。
    async fn on_upstream_peer(
        state: &McpCtx,
        gateway: &ProxyEngine,
        session: &mut Session,
        ctx: &mut RequestState,
    ) -> Result<Box<HttpPeer>> {
        let Some(ref raw_service_name) = state.upstream_service else {
            return Err(ProxyErrorCode::McpUpstreamMissing.into_pingora_error());
        };

        let (service_name, prefix_tls, prefix_protocol) = match parse_mcp_upstream(raw_service_name)
        {
            McpUpstreamTarget::LoadBalance {
                service_name,
                tls,
                protocol,
            } => (service_name, tls, protocol),
            McpUpstreamTarget::InvalidDirect => {
                return Err(ProxyErrorCode::McpUpstreamMustBeLbService.into_pingora_error());
            }
            McpUpstreamTarget::InvalidMcpScheme => {
                return Err(ProxyErrorCode::McpUpstreamCannotBeMcpScheme.into_pingora_error());
            }
        };

        let upstream_config = state
            .mcp_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.upstream_config(&service_name))
            .unwrap_or_default();
        let (is_tls, protocol) = match (prefix_tls, prefix_protocol) {
            (Some(t), Some(p)) => (t, p),
            _ => (upstream_config.tls, upstream_config.protocol),
        };
        let (socket_addr, sni_domain, _) = gateway
            .select_lb_peer(session, ctx, &service_name, is_tls, protocol)
            .await?;
        let peer = gateway.assemble_http_peer(
            ctx,
            PeerBuildSpec {
                socket_addr,
                sni_domain,
                is_tls,
                is_ws: false,
                protocol,
                timeout_slot: None,
                service_slot: None,
                service_name: Some(&service_name),
            },
        );
        Ok(peer)
    }

    /// MCP 响应体组装：缓冲上游体并在 `end_of_stream` 时输出 JSON-RPC 响应。
    fn on_response_body_filter(
        state: &mut McpCtx,
        gateway: &ProxyEngine,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut RequestState,
    ) {
        let status = ctx.upstream_status().unwrap_or(200);
        let start = ctx.upstream_start().or(ctx.request_start());

        let limit = state.response_buffer_limit;
        data::McpDataPlane::handle_response_body_filter(state, body, limit);
        if !end_of_stream {
            *body = None;
            return;
        }

        record_mcp_tool_metrics(gateway, state, status, start);
        if state.is_notification {
            *body = None;
            return;
        }

        let tool_result = data::McpDataPlane::build_upstream_tool_result_ref(state, status, limit);
        let resp = galax_mcp::JsonRpcResponseRef::new(state.request_id.as_ref(), &tool_result);
        if state.transport_mode == TransportMode::Sse {
            push_sse_and_count_drop(gateway, state, &resp);
            *body = None;
        } else {
            let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
            *body = Some(Bytes::from(resp_bytes));
        }
    }

    /// MCP 代理错误响应处理；返回 `true` 表示当前请求由 MCP 会话处理器接管写回。
    async fn on_proxy_error(
        state: &McpCtx,
        gateway: &ProxyEngine,
        session: &mut Session,
        ctx: &mut RequestState,
        err_msg: &str,
        responded: bool,
    ) -> Result<bool> {
        if responded {
            if state.transport_mode == TransportMode::Sse {
                let err = galax_mcp::JsonRpcError::new(
                    state.request_id.clone(),
                    galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
                    err_msg.to_string(),
                );
                push_sse_and_count_drop(gateway, state, &err);
            }
            return Ok(true);
        }

        if state.is_notification {
            log::warn!(
                "MCP 通知类请求 [{:?}] 转发上游失败,按规范不回发错误响应: {err_msg}",
                state.request_id
            );
            write_mcp_short_circuit(session, ctx, 202, Bytes::new()).await?;
            return Ok(true);
        }

        let err = galax_mcp::JsonRpcError::new(
            state.request_id.clone(),
            galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
            err_msg.to_string(),
        );
        if state.transport_mode == TransportMode::Sse {
            push_sse_and_count_drop(gateway, state, &err);
            write_mcp_short_circuit(session, ctx, 202, Bytes::new()).await?;
        } else {
            let err_body = serde_json::to_vec(&err).unwrap_or_default();
            write_mcp_short_circuit(session, ctx, 200, err_body).await?;
        }
        Ok(true)
    }
}
