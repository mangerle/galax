use std::time::Duration;

use async_trait::async_trait;
use log::{debug, error};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use galax_plugin::{GatewayCtx, PluginAction};
use galax_router::UpstreamTarget;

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

/// 上游协议处理策略特征：将通用 HTTP 反向代理与 MCP 协议适配拆分为正交实现，
/// 使代理主干（`filter.rs` / `peer.rs` / `logging.rs`）摆脱协议分支特判。
#[async_trait]
pub(crate) trait UpstreamHandler: Send + Sync {
    /// 挑选并构建上游节点 [`HttpPeer`]。
    async fn upstream_peer(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Box<HttpPeer>>;

    /// 路由命中且前置插件放行后的协议收尾动作（如 MCP 控制面分流）；返回 `true` 表示已短路。
    async fn post_request_filter(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<bool>;

    /// 短路响应头装饰（例如 MCP 路由自动附加 CORS 头）。
    fn decorate_short_circuit_headers(
        &self,
        headers: Option<Vec<(String, String)>>,
    ) -> Option<Vec<(String, String)>>;

    /// 下游请求体流式过滤阶段。
    async fn request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()>;

    /// 发往上游前的请求头改写阶段。
    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()>;

    /// 收到上游响应头后的过滤阶段。
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()>;

    /// 上游响应体流式过滤阶段。
    fn response_body_filter(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Option<Duration>>;

    /// 上游代理失败时的错误响应写回。
    async fn respond_proxy_error(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        info: ProxyErrorInfo<'_>,
    );
}

struct HttpUpstreamHandler;
struct McpUpstreamHandler;

static HTTP_HANDLER: HttpUpstreamHandler = HttpUpstreamHandler;
static MCP_HANDLER: McpUpstreamHandler = McpUpstreamHandler;

/// 根据当前请求上下文选择对应的上游协议策略处理器。
#[inline]
pub(crate) fn select_handler(ctx: &GatewayCtx) -> &'static dyn UpstreamHandler {
    if ctx
        .matched_route
        .as_ref()
        .is_some_and(|r| matches!(r.target, UpstreamTarget::Mcp))
    {
        &MCP_HANDLER
    } else {
        &HTTP_HANDLER
    }
}

/// 运行通用于 HTTP 与 MCP 的后置 `response_filter` 插件链。
async fn run_response_plugins(
    session: &mut Session,
    upstream_response: &mut ResponseHeader,
    ctx: &mut GatewayCtx,
) {
    if let Some(pipeline) = ctx.plugins.clone() {
        for plugin in pipeline.response_filters.iter() {
            if let Err(e) = plugin
                .response_filter(session, upstream_response, ctx)
                .await
            {
                error!("后置插件 [{}] 执行失败: {:?}", plugin.name(), e);
            }
        }
    }
}

/// 注入 DNS 发现源的真实域名 Host 头。
fn apply_dns_host_header(upstream_request: &mut RequestHeader, ctx: &GatewayCtx) {
    if let Some(inst) = &ctx.target_instance
        && let Some(domain) = inst.sni_host.as_deref()
    {
        let _ = upstream_request.insert_header("Host", domain);
    }
}

#[async_trait]
impl UpstreamHandler for HttpUpstreamHandler {
    async fn upstream_peer(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        let route = ctx
            .matched_route
            .clone()
            .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;

        let is_tls = route.target.is_tls();
        let (ip, port, sni_domain, protocol) = match &route.target {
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
                engine
                    .resolve_direct_peer(host, *dir_tls, *dir_proto)
                    .await?
            }
            UpstreamTarget::Mcp => {
                return Err(pingora::Error::new_str(
                    proxy_err::MCP_ROUTE_DIRECT_PROXY_FORBIDDEN,
                ));
            }
        };

        let peer_addr = (ip.as_str(), port);
        debug!(
            "构建连接 Peer: 地址={:?}, TLS={}, SNI={:?}, 协议={:?}",
            peer_addr, is_tls, sni_domain, protocol
        );
        let mut peer = HttpPeer::new(peer_addr, is_tls, sni_domain);
        engine.apply_peer_options(&mut peer, protocol, route.as_ref());
        Ok(Box::new(peer))
    }

    async fn post_request_filter(
        &self,
        _engine: &ProxyEngine,
        _session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> pingora::Result<bool> {
        Ok(false)
    }

    fn decorate_short_circuit_headers(
        &self,
        headers: Option<Vec<(String, String)>>,
    ) -> Option<Vec<(String, String)>> {
        headers
    }

    async fn request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        if let Some(pipeline) = ctx.plugins.clone() {
            for entry in pipeline.request_body_filters.iter() {
                let plugin = &entry.plugin;
                let action = if entry.is_sync {
                    plugin.request_body_filter_sync(session, body, end_of_stream, ctx)
                } else {
                    plugin
                        .request_body_filter(session, body, end_of_stream, ctx)
                        .await
                };
                match action {
                    Ok(PluginAction::Continue) => {}
                    Ok(PluginAction::ShortCircuit {
                        status,
                        body: sc_body,
                        headers,
                        reason,
                    }) => {
                        ctx.mark_short_circuit(status, Some(plugin.name()), reason);
                        record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
                        let _ = respond_short_circuit(session, status, &sc_body, headers).await;
                        *body = None;
                        let req_id = ctx.ensure_request_id().to_string();
                        log::warn!(
                            "[{}] 插件 [{}] 在请求体阶段短路 (status={}),已终止请求转发 | 原因: {}",
                            req_id,
                            plugin.name(),
                            status,
                            ctx.short_circuit_reason.as_deref().unwrap_or("未提供详情")
                        );
                        return Err(pingora::Error::new(pingora::ErrorType::ReadError));
                    }
                    Err(e) => {
                        log::error!(
                            "[{}] 插件 [name={}] 执行 request_body_filter 异常: {:?}",
                            ctx.ensure_request_id(),
                            plugin.name(),
                            e
                        );
                        ctx.mark_short_circuit(
                            500,
                            Some(plugin.name()),
                            Some(format!("请求体插件执行异常: {:?}", e)),
                        );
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
        Ok(())
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        apply_dns_host_header(upstream_request, ctx);
        if let Some(pipeline) = ctx.plugins.clone() {
            for plugin in pipeline.upstream_request_filters.iter() {
                if let Err(e) = plugin
                    .upstream_request_filter(session, upstream_request, ctx)
                    .await
                {
                    error!(
                        "[{}] 插件 [{}] 执行 upstream_request_filter 失败: {:?}",
                        ctx.ensure_request_id(),
                        plugin.name(),
                        e
                    );
                    return Err(pingora::Error::new_str("PluginUpstreamRequestFilterError"));
                }
            }
        }
        Ok(())
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        if ctx.is_websocket && ctx.upstream_status == Some(101) && !ctx.has_incremented_ws_active {
            metrics::WS_ACTIVE_CONNECTIONS.inc();
            ctx.has_incremented_ws_active = true;
        }
        run_response_plugins(session, upstream_response, ctx).await;
        Ok(())
    }

    fn response_body_filter(
        &self,
        _engine: &ProxyEngine,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Option<Duration>> {
        if let Some(pipeline) = ctx.plugins.clone() {
            for plugin in pipeline.response_body_filters.iter() {
                match plugin.response_body_filter(session, body, end_of_stream, ctx) {
                    Ok(PluginAction::Continue) => {}
                    Ok(PluginAction::ShortCircuit { reason, .. }) => {
                        *body = None;
                        let status = ctx.upstream_status.unwrap_or(502);
                        ctx.mark_short_circuit(status, Some(plugin.name()), reason);
                        ctx.response_body_truncated = true;
                        record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
                        let req_id = ctx.ensure_request_id().to_string();
                        log::warn!(
                            "[{}] 插件 [{}] 在响应体阶段短路(status={}),已截断响应 | 原因: {}",
                            req_id,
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
                        );
                    }
                }
            }
        }
        Ok(None)
    }

    async fn respond_proxy_error(
        &self,
        _engine: &ProxyEngine,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
        info: ProxyErrorInfo<'_>,
    ) {
        if info.responded {
            return;
        }
        let err_body =
            GatewayErrorResponse::new_json(Some(info.err_code), "Gateway Error", info.err_msg);
        let _ = respond_short_circuit(session, info.status_code, &err_body, None).await;
    }
}

#[async_trait]
impl UpstreamHandler for McpUpstreamHandler {
    async fn upstream_peer(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        McpProtocolAdapter::on_upstream_peer(engine, session, ctx)
            .await
            .unwrap_or_else(|| Err(pingora::Error::new_str(proxy_err::MCP_UPSTREAM_MISSING)))
    }

    async fn post_request_filter(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<bool> {
        McpProtocolAdapter::handle_mcp_request(engine, session, ctx).await
    }

    fn decorate_short_circuit_headers(
        &self,
        headers: Option<Vec<(String, String)>>,
    ) -> Option<Vec<(String, String)>> {
        Some(mcp::control::mcp_cors_headers(headers))
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        _end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        McpProtocolAdapter::on_request_body_filter(ctx, body);
        Ok(())
    }

    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        apply_dns_host_header(upstream_request, ctx);
        McpProtocolAdapter::on_upstream_request_filter(ctx, upstream_request);
        Ok(())
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<()> {
        McpProtocolAdapter::on_response_filter(ctx, upstream_response);
        run_response_plugins(session, upstream_response, ctx).await;
        Ok(())
    }

    fn response_body_filter(
        &self,
        engine: &ProxyEngine,
        _session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> pingora::Result<Option<Duration>> {
        McpProtocolAdapter::on_response_body_filter(engine, body, end_of_stream, ctx);
        Ok(None)
    }

    async fn respond_proxy_error(
        &self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        info: ProxyErrorInfo<'_>,
    ) {
        if !McpProtocolAdapter::on_proxy_error(engine, session, ctx, info.err_msg, info.responded)
            .await
            && !info.responded
        {
            let err_body =
                GatewayErrorResponse::new_json(Some(info.err_code), "Gateway Error", info.err_msg);
            let _ = respond_short_circuit(session, info.status_code, &err_body, None).await;
        }
    }
}

/// 当常规路由未命中且存在 MCP 端点匹配时，回退至内置 MCP 聚合路由。
pub(crate) fn match_mcp_fallback_route(
    state: &crate::engine::GatewayState,
    req_path: &str,
) -> Option<(
    std::sync::Arc<galax_router::Route>,
    Option<crate::engine::PluginChain>,
)> {
    if state.mcp_registry.is_empty() {
        return None;
    }
    let matched = !matches!(
        galax_mcp::match_endpoint_custom(req_path, &state.mcp_path_prefix, &state.mcp_custom_paths),
        galax_mcp::EndpointMatch::NoMatch
    );
    if !matched {
        return None;
    }
    let mcp_route = state
        .route_registry
        .entries()
        .get(crate::engine::MCP_ROUTE_ID)
        .map(|e| e.route.clone())?;
    let plugins = state.plugin_cache.get(&mcp_route.id).cloned();
    Some((mcp_route, plugins))
}
