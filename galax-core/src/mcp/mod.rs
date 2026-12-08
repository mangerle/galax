//! MCP(Model Context Protocol) 模块网关运行时适配层。
//!
//! 包含控制面短路处理、数据面 tools/call 双向转换与 SSE 长连接会话管理。

pub mod control;
pub mod data;
pub mod session;

use crate::GatewayCtx;
use crate::error::respond_short_circuit;
use crate::metrics;
use crate::proxy::proxy_err;
use bytes::Bytes;
pub use galax_mcp::{McpCtx, TransportMode};
use galax_router::UpstreamTarget;
use pingora::Result;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;
pub use session::SseSessionGuard;

/// 从 `GatewayCtx.protocol_states` 中提取/下转 `McpCtx` 的辅助函数。
pub fn get_mcp_state(ctx: &mut GatewayCtx) -> Option<&mut McpCtx> {
    ctx.get_state_mut::<McpCtx>()
}

/// MCP 统一代理适配器：将 MCP 协议特有的全部数据面与错误面逻辑收敛于此，
/// 避免通用 HTTP 代理主干（`filter.rs` / `peer.rs` / `logging.rs`）散落协议细节分支。
pub struct McpProtocolAdapter;

impl McpProtocolAdapter {
    /// 判断当前 `GatewayCtx` 是否包含生效的 MCP 状态。
    pub fn is_mcp(ctx: &GatewayCtx) -> bool {
        ctx.has_state::<McpCtx>()
    }

    /// 若当前路由为 MCP，为插件短路响应附加 MCP 所需的 CORS 头。
    pub fn wrap_short_circuit_headers(
        ctx: &GatewayCtx,
        headers: Option<Vec<(String, String)>>,
    ) -> Option<Vec<(String, String)>> {
        if ctx
            .matched_route
            .as_ref()
            .is_some_and(|r| matches!(r.target, UpstreamTarget::Mcp))
        {
            Some(control::mcp_cors_headers(headers))
        } else {
            headers
        }
    }

    /// 执行 MCP 请求的分流、控制面短路与数据面改写。
    pub async fn handle_mcp_request(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> Result<bool> {
        control::McpControlPlane::handle_mcp_request(gateway, session, ctx).await
    }

    /// MCP 数据面 `upstream_peer` 分派：若当前请求处于 MCP 状态，按其 `upstream_service`
    /// 解析协议/TLS 并挑选负载均衡节点构建 [`HttpPeer`]。
    pub async fn on_upstream_peer(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> Option<Result<Box<HttpPeer>>> {
        let raw_service_name = {
            let state = get_mcp_state(ctx)?;
            state.upstream_service.clone()
        };
        let raw_service_name = match raw_service_name {
            Some(name) => name,
            None => {
                return Some(Err(pingora::Error::new_str(
                    proxy_err::MCP_UPSTREAM_MISSING,
                )));
            }
        };

        let (service_name, prefix_tls, prefix_protocol) =
            match UpstreamTarget::parse(&raw_service_name) {
                UpstreamTarget::LoadBalance {
                    service_name,
                    is_tls,
                    protocol,
                } => (service_name, Some(is_tls), Some(protocol)),
                _ if !raw_service_name.contains("://") => {
                    (raw_service_name.to_string(), None, None)
                }
                UpstreamTarget::Direct { .. } => {
                    return Some(Err(pingora::Error::new_str(
                        proxy_err::MCP_UPSTREAM_MUST_BE_LB_SERVICE,
                    )));
                }
                UpstreamTarget::Mcp => {
                    return Some(Err(pingora::Error::new_str(
                        proxy_err::MCP_UPSTREAM_CANNOT_BE_MCP_SCHEME,
                    )));
                }
            };

        let (svc_tls, svc_protocol, service_timeout) = gateway
            .base_config
            .load()
            .services
            .get(&service_name)
            .map(|s| (s.tls, s.protocol, s.timeout.clone()))
            .unwrap_or((false, galax_config::UpstreamProtocol::Http, None));
        let (is_tls, protocol) = match (prefix_tls, prefix_protocol) {
            (Some(t), Some(p)) => (t, p),
            _ => (svc_tls, svc_protocol),
        };
        let (ip, port, sni_domain, _) = match gateway
            .select_lb_peer(session, ctx, &service_name, is_tls, protocol)
            .await
        {
            Ok(res) => res,
            Err(e) => return Some(Err(e)),
        };
        let mut peer = HttpPeer::new((ip.as_str(), port), is_tls, sni_domain);
        gateway.apply_mcp_peer_options(&mut peer, protocol, service_timeout.as_ref());
        Some(Ok(Box::new(peer)))
    }

    /// 上游请求头过滤/清洗处理 (§3.8)。
    pub fn handle_upstream_request_filter(
        state: &McpCtx,
        upstream_request: &mut pingora::http::RequestHeader,
    ) {
        data::McpDataPlane::handle_upstream_request_filter(state, upstream_request);
    }

    /// 对 `GatewayCtx` 触发 MCP 上游请求头过滤。
    pub fn on_upstream_request_filter(
        ctx: &mut GatewayCtx,
        upstream_request: &mut pingora::http::RequestHeader,
    ) {
        if let Some(state) = get_mcp_state(ctx) {
            Self::handle_upstream_request_filter(state, upstream_request);
        }
    }

    /// 请求体替换机制 (§3.23)。
    pub fn handle_request_body_filter(state: &mut McpCtx, body: &mut Option<Bytes>) {
        data::McpDataPlane::handle_request_body_filter(state, body);
    }

    /// 对 `GatewayCtx` 触发 MCP 请求体替换。
    pub fn on_request_body_filter(ctx: &mut GatewayCtx, body: &mut Option<Bytes>) {
        if let Some(state) = get_mcp_state(ctx) {
            Self::handle_request_body_filter(state, body);
        }
    }

    /// 响应头清洗与状态码改写处理 (§3.8)。
    pub fn handle_response_filter(
        state: &McpCtx,
        response_header: &mut pingora::http::ResponseHeader,
    ) {
        data::McpDataPlane::handle_response_filter(state, response_header);
    }

    /// 对 `GatewayCtx` 触发 MCP 响应头过滤与 Content-Type 记录。
    pub fn on_response_filter(ctx: &mut GatewayCtx, upstream_response: &mut ResponseHeader) {
        if let Some(state) = get_mcp_state(ctx) {
            if let Some(ct) = upstream_response
                .headers
                .get("Content-Type")
                .and_then(|v| v.to_str().ok())
            {
                state.upstream_content_type = Some(ct.to_string());
            }
            Self::handle_response_filter(state, upstream_response);
        }
    }

    /// 响应体缓冲累积与双侧上限截断处理 (§3.12)。
    pub fn handle_response_body_filter(state: &mut McpCtx, body: &Option<Bytes>, limit: usize) {
        data::McpDataPlane::handle_response_body_filter(state, body, limit);
    }

    /// MCP 响应体组装：缓冲上游体，并在 `end_of_stream` 时构建 JSON-RPC 响应，
    /// SSE 模式经 `session_registry` 推送，Streamable 模式写回 body。
    pub fn on_response_body_filter(
        gateway: &crate::ProxyEngine,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) {
        let limit = gateway.base_config.load().mcp.response_buffer_limit;
        let status = ctx.upstream_status.unwrap_or(200);
        let start = ctx.upstream_start.or(ctx.request_start);

        if let Some(state) = get_mcp_state(ctx) {
            Self::handle_response_body_filter(state, body, limit);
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

                if state.is_notification {
                    *body = None;
                    return;
                }
                let resp = data::McpDataPlane::build_upstream_response(state, status, limit);
                if state.transport_mode == TransportMode::Sse {
                    if let Some(ref sid) = state.session_id
                        && !gateway.session_registry.push_message(sid, &resp)
                    {
                        metrics::MCP_SSE_DROPPED.inc();
                    }
                    *body = None;
                } else {
                    let resp_bytes = serde_json::to_vec(&resp).unwrap_or_default();
                    *body = Some(Bytes::from(resp_bytes));
                }
            } else {
                *body = None;
            }
        }
    }

    /// MCP 代理错误响应处理；返回 `true` 表示当前请求由 MCP 适配器接管写回，
    /// 调用方无需再写通用 HTTP 错误 JSON。
    pub async fn on_proxy_error(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        err_msg: &str,
        responded: bool,
    ) -> bool {
        let Some(state) = get_mcp_state(ctx) else {
            return false;
        };
        if responded {
            if state.transport_mode == TransportMode::Sse {
                let err = galax_mcp::JsonRpcError::new(
                    state.request_id.clone(),
                    galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
                    err_msg.to_string(),
                );
                if let Some(ref sid) = state.session_id
                    && !gateway.session_registry.push_message(sid, &err)
                {
                    metrics::MCP_SSE_DROPPED.inc();
                }
            }
            return true;
        }

        if state.is_notification {
            log::warn!(
                "MCP 通知类请求 [{:?}] 转发上游失败,按规范不回发错误响应: {err_msg}",
                state.request_id
            );
            let headers = control::mcp_cors_headers(None);
            let _ = respond_short_circuit(session, 202, "", Some(headers)).await;
            return true;
        }

        let err = galax_mcp::JsonRpcError::new(
            state.request_id.clone(),
            galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
            err_msg.to_string(),
        );
        if state.transport_mode == TransportMode::Sse {
            if let Some(ref sid) = state.session_id
                && !gateway.session_registry.push_message(sid, &err)
            {
                metrics::MCP_SSE_DROPPED.inc();
            }
            let headers = control::mcp_cors_headers(None);
            let _ = respond_short_circuit(session, 202, "", Some(headers)).await;
        } else {
            let err_body = serde_json::to_string(&err).unwrap_or_default();
            let headers = control::mcp_cors_headers(None);
            let _ = respond_short_circuit(session, 200, &err_body, Some(headers)).await;
        }
        true
    }
}
