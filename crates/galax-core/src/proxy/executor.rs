//! 协议无关的数据面统一驱动层（三态开放内核：`Proxy` / `Local` / `Hybrid`）。
//!
//! # 设计原理（Why）
//! 本模块完全不感知具体协议（MCP / gRPC / Static 等）：
//! - 普通 HTTP/WebSocket 请求（`stream_codec == None`）走零虚表、零额外分配的直通热路径；
//! - 挂载了 [`super::protocol::StreamCodecSession`] 的流式协议通过 `ProxyCtx` 顶层字段分片
//!   同时借用 `&mut ctx.stream_codec` 与 `&mut ctx.state`，彻底消除 `take / restore`
//!   在异步取消路径丢失协议会话的隐患；
//! - 命中 [`super::protocol::LocalRouteHandler`] 的纯本地终端必返回 `Ok(true)` 终结，
//!   命中 [`super::protocol::HybridRouteHandler`] 的混合处理器按返回值决定短路或转入上游代理。

use std::sync::Arc;
use std::time::Duration;

use http::header::{CONTENT_ENCODING, CONTENT_LENGTH, HOST, HeaderMap};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use super::handler::HttpExecutor;
use super::protocol::{HybridRouteHandler, LocalRouteHandler};
use crate::ProxyCtx;
use crate::engine::{CompiledTarget, ProxyEngine};
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::tracing_ctx::{TRACEPARENT_HEADER, TRACESTATE_HEADER};

/// 上游代理失败时的错误信息载体（收敛多参列表）。
pub(crate) struct ProxyErrorInfo<'a> {
    pub(crate) status_code: u16,
    pub(crate) err_code: &'a str,
    pub(crate) err_msg: &'a str,
    pub(crate) responded: bool,
}

/// 注入 DNS 发现源的真实域名 Host 头。
fn apply_dns_host_header(upstream_request: &mut RequestHeader, ctx: &ProxyCtx) {
    if let Some(inst) = ctx.target_instance()
        && let Some(domain) = inst.sni_host.as_deref()
    {
        let _ = upstream_request.insert_header(HOST, domain);
    }
}

/// 写入统一的网关 JSON 错误响应。
async fn respond_gateway_error(
    session: &mut Session,
    status_code: u16,
    err_code: &str,
    err_msg: &str,
) -> pingora::Result<()> {
    let err_body = GatewayErrorResponse::new_json(Some(err_code), "Gateway Error", err_msg);
    respond_short_circuit(session, status_code, err_body, None).await
}

impl ProxyEngine {
    /// 挑选并构建上游节点 [`HttpPeer`]：优先交由流式协议会话接管，默认走标准 HTTP 上游管线。
    pub(crate) async fn dispatch_upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        if let Some(codec) = ctx.stream_codec.as_deref_mut()
            && let Some(result) = codec.upstream_peer(self, session, &mut ctx.state).await
        {
            return result;
        }
        HttpExecutor::upstream_peer(self, session, ctx).await
    }

    /// 路由命中且前置插件放行后的本地/混合托管分发；返回 `true` 表示已由本地完整短路。
    pub(crate) async fn dispatch_post_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        enum PostAction {
            Local(Arc<dyn LocalRouteHandler>),
            Hybrid(Arc<dyn HybridRouteHandler>),
        }
        // 普通 HTTP/WS/gRPC 代理路径直接按借用短路返回 `Ok(false)`，零 Arc 克隆原子写。
        let action = match ctx.matched_entry.as_ref().map(|e| &e.payload.target) {
            Some(CompiledTarget::Local(handler)) => PostAction::Local(Arc::clone(handler)),
            Some(CompiledTarget::Hybrid(handler)) => PostAction::Hybrid(Arc::clone(handler)),
            Some(CompiledTarget::Proxy { .. }) | None => return Ok(false),
        };
        match action {
            PostAction::Local(handler) => {
                handler.handle(self, session, ctx).await?;
                Ok(true)
            }
            PostAction::Hybrid(handler) => handler.handle(self, session, ctx).await,
        }
    }

    /// 下游请求体流式过滤：先执行统一请求体插件链，再按需交由流式协议会话变换。
    pub(crate) async fn dispatch_request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        super::request_body::run_request_body_stage(
            &self.resources.metrics,
            session,
            body,
            end_of_stream,
            ctx,
        )
        .await?;
        if let Some(codec) = ctx.stream_codec.as_deref_mut() {
            return codec
                .on_request_body(
                    &self.resources.metrics,
                    session,
                    &mut ctx.state,
                    body,
                    end_of_stream,
                )
                .resolve()
                .await;
        }
        Ok(())
    }

    /// 发往上游前的请求头改写阶段（纯同步执行，避免冗余异步状态机）。
    pub(crate) fn dispatch_upstream_request_filter(
        &self,
        upstream_request: &mut RequestHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        apply_dns_host_header(upstream_request, ctx);
        if let Some(trace) = ctx.trace_ctx() {
            let traceparent = trace.format_traceparent();
            let _ = upstream_request.insert_header(TRACEPARENT_HEADER, traceparent.as_str());
            if let Some(tracestate) = trace.tracestate() {
                let _ = upstream_request.insert_header(TRACESTATE_HEADER, tracestate);
            }
        }
        let directives = ctx.plugin.upstream_header_directives();
        if directives.strip_content_length() {
            let _ = upstream_request.remove_header(&CONTENT_LENGTH);
        }
        if directives.strip_content_encoding() {
            let _ = upstream_request.remove_header(&CONTENT_ENCODING);
        }
        if let Some(codec) = ctx.stream_codec.as_deref_mut() {
            codec.on_upstream_request(upstream_request);
        }
        Ok(())
    }

    /// 收到上游响应头后的过滤阶段（纯同步执行）。
    pub(crate) fn dispatch_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        if let Some(codec) = ctx.stream_codec.as_deref_mut() {
            codec.on_response_header(&mut ctx.state, upstream_response);
        } else {
            HttpExecutor::on_response_header(self, ctx);
        }
        if let Some(res) = ctx.with_plugin_ctx(|plugins, plugin_ctx| {
            super::plugin_runner::run_response_filters(
                session,
                upstream_response,
                plugins,
                plugin_ctx,
                &self.resources.metrics,
            )
        }) {
            res?;
        }
        Ok(())
    }

    /// 上游响应体流式过滤阶段。
    pub(crate) fn dispatch_response_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Option<Duration>> {
        let run_http_plugins = if let Some(codec) = ctx.stream_codec.as_deref_mut() {
            codec.on_response_body(self, &mut ctx.state, body, end_of_stream)
        } else {
            true
        };
        if run_http_plugins {
            HttpExecutor::response_body_filter(self, session, body, end_of_stream, ctx)
        } else {
            Ok(None)
        }
    }

    /// 上游 HTTP/2 响应 Trailers 过滤阶段。
    pub(crate) fn handle_response_trailer_filter(
        &self,
        upstream_trailers: &HeaderMap,
        ctx: &mut ProxyCtx,
    ) -> Option<bytes::Bytes> {
        let codec = ctx.stream_codec.as_deref_mut()?;
        codec.on_response_trailers(&mut ctx.state, upstream_trailers)
    }

    /// 上游代理失败时的错误响应写回：优先由流式协议会话接管，否则输出统一 JSON 错误。
    pub(crate) async fn dispatch_proxy_error(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        info: ProxyErrorInfo<'_>,
    ) -> pingora::Result<()> {
        if let Some(codec) = ctx.stream_codec.as_deref_mut()
            && codec
                .on_proxy_error(self, session, &mut ctx.state, info.err_msg, info.responded)
                .await?
        {
            return Ok(());
        }
        if !info.responded {
            respond_gateway_error(session, info.status_code, info.err_code, info.err_msg).await?;
        }
        Ok(())
    }
}
