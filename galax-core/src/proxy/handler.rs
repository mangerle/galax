use std::time::Duration;

use log::{debug, error};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use crate::ProxyCtx;
use crate::engine::{CompiledRoute, GatewayState};
use galax_plugin::{HookOutput, PluginAction, PluginPhase, ResponseBodyAction};
use galax_router::{RouteEntry, UpstreamTarget};

use super::filter::record_plugin_short_circuit;
use super::proxy_err;
use crate::engine::ProxyEngine;
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::mcp::{self, McpProtocolAdapter};
use crate::metrics;

/// 上游代理失败时的错误信息载体（收敛多参列表）。
pub(crate) struct ProxyErrorInfo<'a> {
    pub status_code: u16,
    pub err_code: &'a str,
    pub err_msg: &'a str,
    pub responded: bool,
}

/// 上游协议静态枚举分派器：取代 `#[async_trait] dyn UpstreamHandler`，
/// 消除每次请求阶段切换的 `Box<dyn Future>` 堆分配与虚表分派开销。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RouteProtocolHandler {
    Http,
    Mcp,
}

/// 根据当前请求上下文选择对应的上游协议策略处理器。
#[inline]
pub(crate) fn select_handler(ctx: &ProxyCtx) -> RouteProtocolHandler {
    if ctx
        .route()
        .is_some_and(|r| matches!(r.target, UpstreamTarget::Mcp))
    {
        RouteProtocolHandler::Mcp
    } else {
        RouteProtocolHandler::Http
    }
}

/// 运行通用于 HTTP 与 MCP 的后置 `response_filter` 插件链。
async fn run_response_plugins(
    session: &mut Session,
    upstream_response: &mut ResponseHeader,
    ctx: &mut ProxyCtx,
) -> pingora::Result<()> {
    if let Some(ref matched) = ctx.matched_entry {
        for entry in matched.data.plugins.response_filters.iter() {
            ctx.plugin.set_active_slot(entry.slot);
            if let Err(plugin_error) =
                entry
                    .plugin
                    .response_filter(session, upstream_response, &mut ctx.plugin)
            {
                if entry
                    .plugin
                    .error_policy(PluginPhase::ResponseHeader)
                    .should_abort()
                {
                    error!(
                        "后置插件 [{}] 执行失败，按 Fail-Closed 策略终止响应: {:?}",
                        entry.plugin.name(),
                        plugin_error
                    );
                    return Err(pingora::Error::because(
                        pingora::ErrorType::InternalError,
                        "响应头插件执行失败",
                        anyhow::Error::from(plugin_error),
                    ));
                }
                log::warn!(
                    "后置插件 [{}] 执行失败，按 Fail-Open 策略跳过: {:?}",
                    entry.plugin.name(),
                    plugin_error
                );
            }
        }
    }
    Ok(())
}

/// 注入 DNS 发现源的真实域名 Host 头。
fn apply_dns_host_header(upstream_request: &mut RequestHeader, ctx: &ProxyCtx) {
    if let Some(inst) = &ctx.plugin.target_instance
        && let Some(domain) = inst.sni_host.as_deref()
    {
        let _ = upstream_request.insert_header("Host", domain);
    }
}

impl RouteProtocolHandler {
    /// 挑选并构建上游节点 [`HttpPeer`]。
    pub(crate) async fn upstream_peer(
        self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        match self {
            Self::Http => Self::http_upstream_peer(engine, session, ctx).await,
            Self::Mcp => McpProtocolAdapter::on_upstream_peer(engine, session, ctx)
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
            Self::Mcp => McpProtocolAdapter::handle_mcp_request(engine, session, ctx).await,
        }
    }

    /// 短路响应头装饰（例如 MCP 路由自动附加 CORS 头）。
    #[inline]
    pub(crate) fn decorate_short_circuit_headers(
        self,
        headers: Option<Vec<(String, String)>>,
    ) -> Option<Vec<(String, String)>> {
        match self {
            Self::Http => headers,
            Self::Mcp => Some(mcp::control::mcp_cors_headers(headers)),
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
                McpProtocolAdapter::on_request_body_filter(ctx, body);
                Ok(())
            }
        }
    }

    /// 发往上游前的请求头改写阶段。
    pub(crate) async fn upstream_request_filter(
        self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        apply_dns_host_header(upstream_request, ctx);
        if matches!(self, Self::Mcp) {
            McpProtocolAdapter::on_upstream_request_filter(ctx, upstream_request);
        }
        Ok(())
    }

    /// 收到上游响应头后的过滤阶段。
    pub(crate) async fn response_filter(
        self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        match self {
            Self::Http => {
                if ctx.plugin.is_websocket
                    && ctx.plugin.upstream_status == Some(101)
                    && !ctx.plugin.has_incremented_ws_active
                {
                    metrics::WS_ACTIVE_CONNECTIONS.inc();
                    ctx.plugin.has_incremented_ws_active = true;
                }
            }
            Self::Mcp => McpProtocolAdapter::on_response_filter(ctx, upstream_response),
        }
        run_response_plugins(session, upstream_response, ctx).await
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
                McpProtocolAdapter::on_response_body_filter(engine, body, end_of_stream, ctx);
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
                    respond_short_circuit(session, info.status_code, &err_body, None).await?;
                }
                Ok(())
            }
            Self::Mcp => {
                if !McpProtocolAdapter::on_proxy_error(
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
                    respond_short_circuit(session, info.status_code, &err_body, None).await?;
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
        let matched_entry = ctx
            .matched_entry
            .clone()
            .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
        let route = &matched_entry.route;

        let is_tls = route.target.is_tls();
        let (socket_addr, sni_domain, protocol) = match &route.target {
            UpstreamTarget::LoadBalance {
                service_name,
                is_tls: lb_tls,
                protocol: lb_proto,
            } => {
                engine
                    .select_lb_peer(session, ctx, service_name, *lb_tls, *lb_proto)
                    .await?
            }
            UpstreamTarget::Direct {
                host,
                is_tls: dir_tls,
                protocol: dir_proto,
            } => {
                if let Some(ref precompiled) = matched_entry.data.direct_target {
                    engine
                        .resolve_direct_peer_compiled(precompiled, *dir_tls, *dir_proto)
                        .await?
                } else {
                    engine
                        .resolve_direct_peer(host, *dir_tls, *dir_proto)
                        .await?
                }
            }
            UpstreamTarget::Mcp => {
                return Err(pingora::Error::new_str(
                    proxy_err::MCP_ROUTE_DIRECT_PROXY_FORBIDDEN,
                ));
            }
        };

        debug!(
            "构建连接 Peer: 地址={}, TLS={}, SNI={:?}, 协议={:?}",
            socket_addr, is_tls, sni_domain, protocol
        );
        let mut peer = HttpPeer::new(socket_addr, is_tls, sni_domain);
        matched_entry.data.peer_policy.apply_to(&mut peer);
        Ok(Box::new(peer))
    }

    async fn http_request_body_filter(
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        enum BodyAbort {
            ShortCircuit {
                idx: usize,
                status: u16,
                body: bytes::Bytes,
                headers: Option<Vec<(String, String)>>,
                reason: Option<String>,
            },
            Error {
                idx: usize,
                err: anyhow::Error,
            },
        }

        let abort = if let Some(ref matched) = ctx.matched_entry {
            let mut found = None;
            for (idx, entry) in matched.data.plugins.request_body_filters.iter().enumerate() {
                let plugin = &entry.plugin;
                ctx.plugin.set_active_slot(entry.slot);
                let action =
                    match plugin.request_body_filter(session, body, end_of_stream, &mut ctx.plugin)
                    {
                        HookOutput::Ready(res) => res,
                        HookOutput::Pending(fut) => fut.await,
                    };
                match action {
                    Ok(PluginAction::Continue) => {}
                    Ok(PluginAction::ShortCircuit {
                        status,
                        body: sc_body,
                        headers,
                        reason,
                    }) => {
                        found = Some(BodyAbort::ShortCircuit {
                            idx,
                            status,
                            body: sc_body,
                            headers,
                            reason,
                        });
                        break;
                    }
                    Err(err) => {
                        if plugin.error_policy(PluginPhase::RequestBody).should_abort() {
                            found = Some(BodyAbort::Error {
                                idx,
                                err: anyhow::Error::from(err),
                            });
                            break;
                        }
                        log::warn!(
                            "插件 [{}] 请求体过滤失败，按 Fail-Open 策略跳过: {:?}",
                            plugin.name(),
                            err
                        );
                    }
                }
            }
            found
        } else {
            return Ok(());
        };

        let Some(abort) = abort else {
            return Ok(());
        };
        match abort {
            BodyAbort::ShortCircuit {
                idx,
                status,
                body: sc_body,
                headers,
                reason,
            } => {
                let plugin = ctx
                    .matched_entry
                    .as_ref()
                    .map(|m| m.data.plugins.request_body_filters[idx].plugin.clone())
                    .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
                ctx.plugin
                    .mark_short_circuit(status, Some(plugin.name()), reason);
                record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
                respond_short_circuit(session, status, &sc_body, headers).await?;
                *body = None;
                let req_id = ctx.plugin.ensure_request_id().to_string();
                log::warn!(
                    "[{}] 插件 [{}] 在请求体阶段短路 (status={}),已终止请求转发 | 原因: {}",
                    req_id,
                    plugin.name(),
                    status,
                    ctx.plugin
                        .short_circuit_reason
                        .as_deref()
                        .unwrap_or("未提供详情")
                );
                Err(pingora::Error::new(pingora::ErrorType::ReadError))
            }
            BodyAbort::Error { idx, err } => {
                let plugin = ctx
                    .matched_entry
                    .as_ref()
                    .map(|m| m.data.plugins.request_body_filters[idx].plugin.clone())
                    .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
                log::error!(
                    "[{}] 插件 [name={}] 执行 request_body_filter 异常: {:?}",
                    ctx.plugin.ensure_request_id(),
                    plugin.name(),
                    err
                );
                ctx.plugin.mark_short_circuit(
                    500,
                    Some(plugin.name()),
                    Some(format!("请求体插件执行异常: {:?}", err)),
                );
                record_plugin_short_circuit(ctx, session, plugin.as_ref(), 500);
                let err_json = GatewayErrorResponse::new_json(
                    None,
                    "Internal Server Error",
                    "网关内部插件请求体处理失败",
                );
                respond_short_circuit(session, 500, &err_json, None).await?;
                *body = None;
                Err(pingora::Error::new(pingora::ErrorType::ReadError))
            }
        }
    }

    fn http_response_body_filter(
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Option<Duration>> {
        let sc = if let Some(ref matched) = ctx.matched_entry {
            let mut found = None;
            for (idx, entry) in matched
                .data
                .plugins
                .response_body_filters
                .iter()
                .enumerate()
            {
                let plugin = &entry.plugin;
                ctx.plugin.set_active_slot(entry.slot);
                match plugin.response_body_filter(session, body, end_of_stream, &mut ctx.plugin) {
                    Ok(ResponseBodyAction::Continue) => {}
                    Ok(ResponseBodyAction::Truncate { reason }) => {
                        found = Some((idx, reason));
                        break;
                    }
                    Err(error) => {
                        if plugin
                            .error_policy(PluginPhase::ResponseBody)
                            .should_abort()
                        {
                            log::error!(
                                "插件 [name={}] 执行 response_body_filter 失败，按 Fail-Closed 策略截断响应: {:?}",
                                plugin.name(),
                                error
                            );
                            found = Some((idx, format!("响应体插件执行失败: {error}")));
                            break;
                        }
                        log::warn!(
                            "插件 [name={}] 执行 response_body_filter 失败，按 Fail-Open 策略跳过: {:?}",
                            plugin.name(),
                            error
                        );
                    }
                }
            }
            found
        } else {
            return Ok(None);
        };

        if let Some((idx, reason)) = sc {
            let plugin = ctx
                .matched_entry
                .as_ref()
                .map(|m| m.data.plugins.response_body_filters[idx].plugin.clone())
                .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
            *body = None;
            let status = ctx.plugin.upstream_status.unwrap_or(502);
            ctx.plugin
                .mark_short_circuit(status, Some(plugin.name()), Some(reason));
            ctx.plugin.response_body_truncated = true;
            record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
            let req_id = ctx.plugin.ensure_request_id().to_string();
            log::warn!(
                "[{}] 插件 [{}] 在响应体阶段短路(status={}),已截断响应 | 原因: {}",
                req_id,
                plugin.name(),
                status,
                ctx.plugin
                    .short_circuit_reason
                    .as_deref()
                    .unwrap_or("未提供详情")
            );
            return Err(pingora::Error::new(pingora::ErrorType::ReadError));
        }
        Ok(None)
    }
}

/// 当常规路由未命中且存在 MCP 端点匹配时，回退至内置 MCP 聚合路由。
pub(crate) fn match_mcp_fallback_route(
    state: &GatewayState,
    req_path: &str,
) -> Option<std::sync::Arc<RouteEntry<CompiledRoute>>> {
    if state.mcp.registry().is_empty() {
        return None;
    }
    let matched = !matches!(
        state.mcp.match_endpoint(req_path),
        galax_mcp::EndpointMatch::NoMatch
    );
    if !matched {
        return None;
    }
    state
        .route_registry
        .entries()
        .get(crate::engine::MCP_ROUTE_ID)
        .cloned()
}
