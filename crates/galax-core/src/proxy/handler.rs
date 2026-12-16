use galax_plugin::{OutcomeInfo, RequestInfo, UpstreamInfo};
use std::borrow::Cow;
use std::time::Duration;

use http::header::{CONTENT_ENCODING, CONTENT_LENGTH, HOST};
use log::debug;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use crate::ProxyCtx;
use crate::engine::{CompiledRoute, GatewayGeneration, RouteExecutor};
use galax_model::{UpstreamProtocol, UpstreamTarget};
use galax_router::RouteEntry;

use super::plugin_runner::{RequestPluginOutcome, run_request_body_filters};
use super::proxy_err;
use super::short_circuit::{record_plugin_short_circuit, record_short_circuit};
use crate::engine::ProxyEngine;
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::mcp::{self, McpSessionHandler};

/// 上游代理失败时的错误信息载体（收敛多参列表）。
pub(crate) struct ProxyErrorInfo<'a> {
    pub status_code: u16,
    pub err_code: &'a str,
    pub err_msg: &'a str,
    pub responded: bool,
}

/// 注入 DNS 发现源的真实域名 Host 头。
fn apply_dns_host_header(upstream_request: &mut RequestHeader, ctx: &ProxyCtx) {
    if let Some(inst) = ctx.plugin.target_instance()
        && let Some(domain) = inst.sni_host.as_deref()
    {
        let _ = upstream_request.insert_header(HOST, domain);
    }
}

impl RouteExecutor {
    /// 挑选并构建上游节点 [`HttpPeer`]。
    pub(crate) async fn upstream_peer(
        self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        match self {
            Self::Http => Self::http_upstream_peer(engine, session, ctx).await,
            Self::Mcp => McpSessionHandler::on_upstream_peer(engine, session, ctx)
                .await
                .unwrap_or_else(|| Err(pingora::Error::new_str(proxy_err::MCP_UPSTREAM_MISSING))),
        }
    }

    /// 路由命中且前置插件放行后的协议收尾动作（如 MCP 控制面分流）；返回 `true` 表示已短路。
    pub(crate) async fn post_request_filter(
        self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        match self {
            Self::Http => Ok(false),
            Self::Mcp => McpSessionHandler::handle_control_request(engine, session, ctx).await,
        }
    }

    /// 短路响应头装饰（例如 MCP 路由自动附加 CORS 头）。
    #[inline]
    pub(crate) fn decorate_short_circuit_headers(
        self,
        headers: Option<galax_plugin::ShortCircuitHeaders>,
    ) -> Option<galax_plugin::ShortCircuitHeaders> {
        match self {
            Self::Http => headers,
            Self::Mcp => Some(mcp::control::mcp_cors_headers(headers.as_deref())),
        }
    }

    /// 下游请求体流式过滤阶段。
    pub(crate) async fn request_body_filter(
        self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        match self {
            Self::Http => Self::http_request_body_filter(session, body, end_of_stream, ctx).await,
            Self::Mcp => {
                McpSessionHandler::on_request_body_filter(ctx, body);
                Ok(())
            }
        }
    }

    /// 发往上游前的请求头改写阶段（纯同步执行，避免冗余异步状态机）。
    pub(crate) fn upstream_request_filter(
        self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        apply_dns_host_header(upstream_request, ctx);
        if ctx.plugin.strip_upstream_content_length() {
            let _ = upstream_request.remove_header(&CONTENT_LENGTH);
        }
        if ctx.plugin.strip_upstream_content_encoding() {
            let _ = upstream_request.remove_header(&CONTENT_ENCODING);
        }
        if matches!(self, Self::Mcp) {
            McpSessionHandler::on_upstream_request_filter(ctx, upstream_request);
        }
        Ok(())
    }

    /// 收到上游响应头后的过滤阶段（纯同步执行，避免冗余异步状态机）。
    pub(crate) fn response_filter(
        self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        match self {
            Self::Http => {
                if ctx.plugin.is_websocket()
                    && ctx.plugin.upstream_status() == Some(101)
                    && !ctx.has_incremented_ws_active
                {
                    ctx.metrics.ws_active_connections.inc();
                    ctx.has_incremented_ws_active = true;
                }
            }
            Self::Mcp => McpSessionHandler::on_response_filter(ctx, upstream_response),
        }
        if let Some(ref matched) = ctx.matched_entry {
            super::plugin_runner::run_response_filters(
                session,
                upstream_response,
                &matched.payload.plugins,
                &mut ctx.plugin,
            )?;
        }
        Ok(())
    }

    /// 上游响应体流式过滤阶段。
    pub(crate) fn response_body_filter(
        self,
        engine: &ProxyEngine,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Option<Duration>> {
        match self {
            Self::Http => Self::http_response_body_filter(session, body, end_of_stream, ctx),
            Self::Mcp => {
                McpSessionHandler::on_response_body_filter(engine, body, end_of_stream, ctx);
                Ok(None)
            }
        }
    }

    /// 上游代理失败时的错误响应写回。
    pub(crate) async fn respond_proxy_error(
        self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        info: ProxyErrorInfo<'_>,
    ) -> pingora::Result<()> {
        match self {
            Self::Http => {
                if !info.responded {
                    let err_body = GatewayErrorResponse::new_json(
                        Some(info.err_code),
                        "Gateway Error",
                        info.err_msg,
                    );
                    respond_short_circuit(session, info.status_code, err_body, None).await?;
                }
                Ok(())
            }
            Self::Mcp => {
                if !McpSessionHandler::on_proxy_error(
                    engine,
                    session,
                    ctx,
                    info.err_msg,
                    info.responded,
                )
                .await?
                    && !info.responded
                {
                    let err_body = GatewayErrorResponse::new_json(
                        Some(info.err_code),
                        "Gateway Error",
                        info.err_msg,
                    );
                    respond_short_circuit(session, info.status_code, err_body, None).await?;
                }
                Ok(())
            }
        }
    }

    async fn http_upstream_peer(
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        enum TargetKind {
            LoadBalance {
                is_tls: bool,
                protocol: UpstreamProtocol,
            },
            Direct {
                is_tls: bool,
                protocol: UpstreamProtocol,
            },
        }

        let (target_kind, is_tls, is_ws, timeout_slot, service_slot) = {
            let matched = ctx
                .matched_entry
                .as_ref()
                .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
            let route = &matched.route;
            let kind = match &route.target {
                UpstreamTarget::LoadBalance {
                    is_tls, protocol, ..
                } => TargetKind::LoadBalance {
                    is_tls: *is_tls,
                    protocol: *protocol,
                },
                UpstreamTarget::Direct {
                    is_tls, protocol, ..
                } => TargetKind::Direct {
                    is_tls: *is_tls,
                    protocol: *protocol,
                },
                UpstreamTarget::Mcp => {
                    return Err(pingora::Error::new_str(
                        proxy_err::MCP_ROUTE_DIRECT_PROXY_FORBIDDEN,
                    ));
                }
            };
            (
                kind,
                route.target.is_tls(),
                route.target.is_ws(),
                matched.payload.timeout_slot,
                matched.payload.service_slot,
            )
        };

        let (socket_addr, sni_domain, protocol) = match target_kind {
            TargetKind::LoadBalance {
                is_tls: lb_tls,
                protocol: lb_proto,
            } => {
                engine
                    .select_matched_lb_peer(session, ctx, lb_tls, lb_proto)
                    .await?
            }
            TargetKind::Direct {
                is_tls: dir_tls,
                protocol: dir_proto,
            } => {
                let matched = ctx
                    .matched_entry
                    .as_ref()
                    .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
                if let Some(ref precompiled) = matched.payload.direct_target {
                    engine
                        .resolve_direct_peer_compiled(precompiled, dir_tls, dir_proto)
                        .await?
                } else if let UpstreamTarget::Direct { host, .. } = &matched.route.target {
                    engine.resolve_direct_peer(host, dir_tls, dir_proto).await?
                } else {
                    return Err(pingora::Error::new_str(proxy_err::ROUTE_MISSING));
                }
            }
        };

        debug!(
            "构建连接 Peer: 地址={}, TLS={}, SNI={:?}, 协议={:?}",
            socket_addr, is_tls, sni_domain, protocol
        );
        let mut peer = HttpPeer::new(socket_addr, is_tls, sni_domain);
        let fallback_guard;
        let state: &GatewayGeneration = match ctx.generation() {
            Some(snapshot) => snapshot,
            None => {
                fallback_guard = engine.state.load();
                &fallback_guard
            }
        };
        let peer_policy = if let Some(timeout_slot) = timeout_slot
            && let Some(compiled) = state.route_timeout_policy_by_slot(timeout_slot)
        {
            compiled.for_protocol(protocol, is_ws)
        } else if let Some(service_slot) = service_slot
            && let Some(svc) = state.service_policy_by_slot(service_slot)
        {
            svc.peer_policy_for(protocol, is_ws)
        } else {
            state.default_peer_policies().for_protocol(protocol, is_ws)
        };
        peer_policy.apply_to(&mut peer);
        // 仅允许请求级超时（如 gRPC grpc-timeout）向更短方向收紧读超时，防止外部请求绕过网关上限
        if let Some(override_read) = ctx.plugin.upstream_read_timeout() {
            peer.options.read_timeout = Some(match peer.options.read_timeout {
                Some(configured) => configured.min(override_read),
                None => override_read,
            });
        }
        Ok(Box::new(peer))
    }

    async fn http_request_body_filter(
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        let outcome = {
            let Some(matched) = ctx.matched_entry.as_ref() else {
                return Ok(());
            };
            run_request_body_filters(
                session,
                body,
                end_of_stream,
                &matched.payload.plugins,
                &mut ctx.plugin,
            )
            .await
        };

        match outcome {
            RequestPluginOutcome::Continue => Ok(()),
            RequestPluginOutcome::ShortCircuit(short_circuit) => {
                Self::respond_request_body_short_circuit(session, body, ctx, short_circuit).await
            }
            RequestPluginOutcome::Failed { index, error } => {
                Self::respond_request_body_failure(session, body, ctx, index, &error).await
            }
        }
    }

    /// 写回请求体插件短路响应。
    async fn respond_request_body_short_circuit(
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        ctx: &mut ProxyCtx,
        short_circuit: super::plugin_runner::RequestPluginShortCircuit,
    ) -> pingora::Result<()> {
        let plugin = ctx
            .matched_entry
            .as_ref()
            .map(|matched| {
                matched.payload.plugins.request_body_filters[short_circuit.index]
                    .plugin
                    .clone()
            })
            .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
        ctx.plugin.mark_short_circuit(
            short_circuit.status,
            Some(plugin.name()),
            short_circuit.reason,
        );
        respond_short_circuit(
            session,
            short_circuit.status,
            short_circuit.body,
            short_circuit.headers.as_deref(),
        )
        .await?;
        record_plugin_short_circuit(ctx, session, plugin.as_ref(), short_circuit.status);
        *body = None;
        let request_id = ctx.plugin.ensure_request_id().to_string();
        log::warn!(
            "[{}] 插件 [{}] 在请求体阶段短路 (status={}),已终止请求转发 | 原因: {}",
            request_id,
            plugin.name(),
            short_circuit.status,
            ctx.plugin.short_circuit_reason().unwrap_or("未提供详情")
        );
        Err(pingora::Error::new(pingora::ErrorType::ReadError))
    }

    /// 写回请求体插件 Fail-Closed 错误响应。
    async fn respond_request_body_failure(
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        ctx: &mut ProxyCtx,
        index: usize,
        error: &anyhow::Error,
    ) -> pingora::Result<()> {
        let plugin = ctx
            .matched_entry
            .as_ref()
            .map(|matched| {
                matched.payload.plugins.request_body_filters[index]
                    .plugin
                    .clone()
            })
            .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
        log::error!(
            "[{}] 插件 [name={}] 执行 request_body_filter 异常: {:?}",
            ctx.plugin.ensure_request_id(),
            plugin.name(),
            error
        );
        ctx.plugin.mark_short_circuit(
            500,
            Some(plugin.name()),
            Some(Cow::Owned(format!("请求体插件执行异常: {error:?}"))),
        );
        let error_body = GatewayErrorResponse::new_json(
            None,
            "Internal Server Error",
            "网关内部插件请求体处理失败",
        );
        respond_short_circuit(session, 500, error_body, None).await?;
        record_short_circuit(ctx, session, plugin.name(), 500);
        *body = None;
        Err(pingora::Error::new(pingora::ErrorType::ReadError))
    }

    fn http_response_body_filter(
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Option<Duration>> {
        let failure = {
            let Some(matched) = ctx.matched_entry.as_ref() else {
                return Ok(None);
            };
            super::plugin_runner::run_response_body_filters(
                session,
                body,
                end_of_stream,
                &matched.payload.plugins,
                &mut ctx.plugin,
            )
        };

        let Some(failure) = failure else {
            return Ok(None);
        };
        let plugin = ctx
            .matched_entry
            .as_ref()
            .map(|matched| {
                matched.payload.plugins.response_body_filters[failure.plugin_index]
                    .plugin
                    .clone()
            })
            .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
        *body = None;
        let status = ctx.plugin.upstream_status().unwrap_or(502);
        ctx.plugin
            .mark_short_circuit(status, Some(plugin.name()), Some(failure.reason));
        ctx.plugin.mark_response_body_truncated();
        record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
        let request_id = ctx.plugin.ensure_request_id().to_string();
        log::warn!(
            "[{}] 插件 [{}] 在响应体阶段截断(status={}),已终止响应 | 原因: {}",
            request_id,
            plugin.name(),
            status,
            ctx.plugin.short_circuit_reason().unwrap_or("未提供详情")
        );
        Err(pingora::Error::new(pingora::ErrorType::ReadError))
    }
}

/// 当常规路由未命中且存在 MCP 端点匹配时，回退至内置 MCP 聚合路由并附带预匹配端点结果。
pub(crate) fn match_mcp_fallback_route(
    state: &GatewayGeneration,
    req_path: &str,
) -> Option<(
    std::sync::Arc<RouteEntry<CompiledRoute>>,
    galax_mcp::EndpointMatch,
)> {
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
        .get(crate::engine::MCP_ROUTE_ID)
        .cloned()?;
    Some((entry, endpoint))
}
