use pingora::proxy::Session;

use galax_plugin::GatewayCtx;
use galax_router::UpstreamTarget;

use super::timeout::record_request;
use crate::engine::Gateway;
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::mcp;
use crate::metrics;

impl Gateway {
    pub(crate) async fn handle_logging(
        &self,
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut GatewayCtx,
    ) {
        if let Some(ref inst) = ctx.target_instance {
            inst.active_conns
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
        if ctx.request_start.is_some() {
            metrics::ACTIVE_REQUESTS.dec();
        }
        if ctx.has_incremented_ws_active {
            metrics::WS_ACTIVE_CONNECTIONS.dec();
        }

        {
            let method = session.req_header().method.as_str();
            let route = ctx.route_id();

            if !ctx.short_circuited {
                let status = ctx.upstream_status.unwrap_or(0);
                record_request(route, method, status);
            }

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

    pub(crate) async fn handle_fail_to_proxy(
        &self,
        session: &mut Session,
        e: &pingora::Error,
        ctx: &mut GatewayCtx,
    ) -> pingora::proxy::FailToProxy {
        let target_service = if let Some(state) = mcp::get_mcp_state(ctx) {
            state
                .upstream_service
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

        if let Some(state) = mcp::get_mcp_state(ctx) {
            let id = state.request_id.clone();
            let err = galax_mcp::JsonRpcError::new(
                id,
                galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
                err_msg.clone(),
            );
            if state.transport_mode == mcp::TransportMode::Sse {
                if let Some(ref sid) = state.session_id {
                    let data = serde_json::to_string(&err).unwrap_or_default();
                    let event = galax_mcp::SseEvent::new_event(sid, "message", &data);
                    if let Some(tx) = self.session_registry.get(sid) {
                        let _ = tx.try_send(event);
                    }
                }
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
}
