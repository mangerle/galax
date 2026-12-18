//! MCP(Model Context Protocol) 模块网关运行时适配层。
//!
//! 包含控制面短路处理、数据面 tools/call 双向转换与 SSE 长连接会话管理。

use std::sync::Arc;

use galax_plugin::{RequestInfo, UpstreamInfo};
use galax_router::RouteEntry;
pub mod control;
pub mod data;
pub mod session;

use crate::ProxyCtx;
use crate::engine::{CompiledRoute, GatewayGeneration, MCP_ROUTE_ID};
use crate::proxy::proxy_err;
use crate::proxy::short_circuit::respond_decorated_short_circuit;
use crate::proxy::timeout::PrecomputedPeerPolicy;
use bytes::Bytes;
pub use galax_mcp::{McpCtx, McpUpstreamTarget, TransportMode, parse_mcp_upstream};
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
    ctx: &mut ProxyCtx,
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

/// 当常规路由未命中且存在 MCP 端点匹配时，回退至内置 MCP 聚合路由并附带预匹配端点结果。
pub(crate) fn match_fallback_route(
    state: &GatewayGeneration,
    req_path: &str,
) -> Option<(Arc<RouteEntry<CompiledRoute>>, galax_mcp::EndpointMatch)> {
    if state.mcp().registry().is_empty() {
        return None;
    }
    let endpoint = state.mcp().match_endpoint(req_path);
    if matches!(endpoint, galax_mcp::EndpointMatch::NoMatch) {
        return None;
    }
    let entry = state
        .route_registry()
        .entries()
        .get(MCP_ROUTE_ID)
        .cloned()?;
    Some((entry, endpoint))
}

/// MCP 统一会话处理器：集中封装 MCP 路由在代理各生命周期阶段的控制面、数据面与错误面职责。
pub struct McpSessionHandler;

impl McpSessionHandler {
    /// 控制面请求分流（`tools/list` / `initialize` / SSE 握手等）；返回 `true` 表示已完成响应短路。
    pub async fn handle_control_request(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> Result<bool> {
        control::McpControlPlane::handle_mcp_request(gateway, session, ctx).await
    }

    /// MCP 数据面 `upstream_peer` 分派：按 `upstream_service` 解析协议/TLS 并选取负载节点。
    pub async fn on_upstream_peer(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> Option<Result<Box<HttpPeer>>> {
        let (raw_service_name, mcp_snapshot) = {
            let state = ctx.mcp_ctx_mut()?;
            (state.upstream_service.clone(), state.mcp_snapshot.clone())
        };
        let Some(raw_service_name) = raw_service_name else {
            return Some(Err(pingora::Error::new_str(
                proxy_err::MCP_UPSTREAM_MISSING,
            )));
        };

        let (service_name, prefix_tls, prefix_protocol) =
            match parse_mcp_upstream(&raw_service_name) {
                McpUpstreamTarget::LoadBalance {
                    service_name,
                    tls,
                    protocol,
                } => (service_name, tls, protocol),
                McpUpstreamTarget::InvalidDirect => {
                    return Some(Err(pingora::Error::new_str(
                        proxy_err::MCP_UPSTREAM_MUST_BE_LB_SERVICE,
                    )));
                }
                McpUpstreamTarget::InvalidMcpScheme => {
                    return Some(Err(pingora::Error::new_str(
                        proxy_err::MCP_UPSTREAM_CANNOT_BE_MCP_SCHEME,
                    )));
                }
            };

        let upstream_config = mcp_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.upstream_config(&service_name))
            .unwrap_or_default();
        let (is_tls, protocol) = match (prefix_tls, prefix_protocol) {
            (Some(t), Some(p)) => (t, p),
            _ => (upstream_config.tls, upstream_config.protocol),
        };
        let (socket_addr, sni_domain, _) = match gateway
            .select_lb_peer(session, ctx, &service_name, is_tls, protocol)
            .await
        {
            Ok(res) => res,
            Err(e) => return Some(Err(e)),
        };
        let mut peer = HttpPeer::new(socket_addr, is_tls, sni_domain);
        let fallback_guard;
        let generation: &GatewayGeneration = match ctx.generation() {
            Some(snapshot) => snapshot,
            None => {
                fallback_guard = gateway.state.load();
                &fallback_guard
            }
        };
        resolve_mcp_peer_policy(generation, &service_name, protocol).apply_to(&mut peer);
        Some(Ok(Box::new(peer)))
    }

    /// MCP 请求体替换（将 JSON-RPC 入参转为下游 REST 上游请求体）。
    pub fn on_request_body_filter(ctx: &mut ProxyCtx, body: &mut Option<Bytes>) {
        if let Some(state) = ctx.mcp_ctx_mut() {
            data::McpDataPlane::handle_request_body_filter(state, body);
        }
    }

    /// MCP 发往上游前的请求头与重算长度注入。
    pub fn on_upstream_request_filter(ctx: &mut ProxyCtx, upstream_request: &mut RequestHeader) {
        if let Some(state) = ctx.mcp_ctx_mut() {
            data::McpDataPlane::handle_upstream_request_filter(state, upstream_request);
        }
    }

    /// MCP 响应头过滤与 `Content-Type` 记录。
    pub fn on_response_filter(ctx: &mut ProxyCtx, upstream_response: &mut ResponseHeader) {
        if let Some(state) = ctx.mcp_ctx_mut() {
            if let Some(ct) = upstream_response
                .headers
                .get("Content-Type")
                .and_then(|v| v.to_str().ok())
            {
                state.upstream_content_type = Some(ct.to_string());
            }
            data::McpDataPlane::handle_response_filter(state, upstream_response);
        }
    }

    /// MCP 响应体组装：缓冲上游体并在 `end_of_stream` 时输出 JSON-RPC 响应。
    pub fn on_response_body_filter(
        gateway: &crate::ProxyEngine,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) {
        let status = ctx.plugin.upstream_status().unwrap_or(200);
        let start = ctx.plugin.upstream_start().or(ctx.plugin.request_start());
        let Some(state) = ctx.mcp_ctx_mut() else {
            return;
        };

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
    pub async fn on_proxy_error(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        err_msg: &str,
        responded: bool,
    ) -> Result<bool> {
        let (transport_mode, is_notification, request_id) = {
            let Some(state) = ctx.mcp_ctx_mut() else {
                return Ok(false);
            };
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
            (
                state.transport_mode,
                state.is_notification,
                state.request_id.clone(),
            )
        };

        if is_notification {
            log::warn!(
                "MCP 通知类请求 [{:?}] 转发上游失败,按规范不回发错误响应: {err_msg}",
                request_id
            );
            write_mcp_short_circuit(session, ctx, 202, Bytes::new()).await?;
            return Ok(true);
        }

        let err = galax_mcp::JsonRpcError::new(
            request_id,
            galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
            err_msg.to_string(),
        );
        if transport_mode == TransportMode::Sse {
            if let Some(state) = ctx.mcp_ctx() {
                push_sse_and_count_drop(gateway, state, &err);
            }
            write_mcp_short_circuit(session, ctx, 202, Bytes::new()).await?;
        } else {
            let err_body = serde_json::to_vec(&err).unwrap_or_default();
            write_mcp_short_circuit(session, ctx, 200, err_body).await?;
        }
        Ok(true)
    }
}
