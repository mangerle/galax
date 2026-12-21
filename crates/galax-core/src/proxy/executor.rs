//! 协议执行器分发层：将编译期固化的 [`RouteExecutor`] 静态分派到 HTTP 或 MCP 协议实现。
//!
//! # 设计原理（Why）
//! 路由匹配阶段已一次性确定协议执行器，请求生命周期仅执行静态枚举分派即可避免虚表
//! 与装箱开销。将协议分发集中在本模块后，[`super::handler::HttpExecutor`] 回归纯 HTTP
//! 代理职责，MCP 会话逻辑收敛在 `mcp` 模块，避免单一处理器文件随协议能力增长而混杂膨胀。

use std::time::Duration;

use http::header::{CONTENT_ENCODING, CONTENT_LENGTH, HOST};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use super::ProxyErrorCode;
use super::handler::HttpExecutor;
use crate::ProxyCtx;
use crate::engine::{ProxyEngine, RouteExecutor};
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::grpc_transcode::GrpcTranscodeHandler;
use crate::mcp::McpSessionHandler;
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

impl RouteExecutor {
    /// 挑选并构建上游节点 [`HttpPeer`]。
    pub(crate) async fn upstream_peer(
        self,
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        match self {
            Self::Http => HttpExecutor::upstream_peer(engine, session, ctx).await,
            Self::Mcp => McpSessionHandler::on_upstream_peer(engine, session, ctx)
                .await
                .unwrap_or_else(|| Err(ProxyErrorCode::McpUpstreamMissing.into_pingora_error())),
            Self::Static => Err(ProxyErrorCode::StaticRouteNoUpstream.into_pingora_error()),
            Self::GrpcTranscode => {
                GrpcTranscodeHandler::on_upstream_peer(engine, session, ctx).await
            }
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
            Self::Static => {
                super::static_files::handle_static_request(session, ctx).await?;
                Ok(true)
            }
            Self::GrpcTranscode => Ok(false),
        }
    }

    /// 下游请求体流式过滤阶段。
    pub(crate) async fn request_body_filter(
        self,
        engine: &ProxyEngine,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        match self {
            Self::Http => {
                HttpExecutor::request_body_filter(engine, session, body, end_of_stream, ctx).await
            }
            Self::Mcp => {
                // 控制面预读阶段已执行过插件链时此处直接跳过，避免对转换后的上游请求体重复执行；
                // 若未执行则作为兜底在同一阶段运行，随后由协议层完成上游体替换。
                super::request_body::run_request_body_stage(
                    &engine.resources.metrics,
                    session,
                    body,
                    end_of_stream,
                    ctx,
                )
                .await?;
                McpSessionHandler::on_request_body_filter(ctx, body);
                Ok(())
            }
            Self::Static => Ok(()),
            Self::GrpcTranscode => {
                // 先执行请求体插件链（如 BodySizeLimit/WAF/JSON 校验），再编码为 Protobuf gRPC 请求帧。
                super::request_body::run_request_body_stage(
                    &engine.resources.metrics,
                    session,
                    body,
                    end_of_stream,
                    ctx,
                )
                .await?;
                GrpcTranscodeHandler::on_request_body_filter(
                    &engine.resources.metrics,
                    session,
                    ctx,
                    body,
                    end_of_stream,
                )
                .await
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
        if matches!(self, Self::Mcp) {
            McpSessionHandler::on_upstream_request_filter(ctx, upstream_request);
        } else if matches!(self, Self::GrpcTranscode) {
            GrpcTranscodeHandler::on_upstream_request_filter(ctx, upstream_request);
        }
        Ok(())
    }

    /// 收到上游响应头后的过滤阶段（纯同步执行，避免冗余异步状态机）。
    pub(crate) fn response_filter(
        self,
        engine: &ProxyEngine,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        match self {
            Self::Http => HttpExecutor::on_response_header(engine, ctx),
            Self::Mcp => McpSessionHandler::on_response_filter(ctx, upstream_response),
            Self::Static => {}
            Self::GrpcTranscode => {
                GrpcTranscodeHandler::on_response_filter(ctx, upstream_response);
            }
        }
        if let Some(res) = ctx.with_plugin_ctx(|plugins, plugin_ctx| {
            super::plugin_runner::run_response_filters(
                session,
                upstream_response,
                plugins,
                plugin_ctx,
            )
        }) {
            res?;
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
            Self::Http => {
                HttpExecutor::response_body_filter(engine, session, body, end_of_stream, ctx)
            }
            Self::Mcp => {
                McpSessionHandler::on_response_body_filter(engine, body, end_of_stream, ctx);
                Ok(None)
            }
            Self::Static => Ok(None),
            Self::GrpcTranscode => {
                // 先完成 gRPC 帧 -> JSON/SSE 解码，再交由响应体插件链处理（如脱敏/改写/压缩）。
                GrpcTranscodeHandler::on_response_body_filter(ctx, body, end_of_stream);
                HttpExecutor::response_body_filter(engine, session, body, end_of_stream, ctx)
            }
        }
    }

    /// 上游 HTTP/2 响应 Trailers 过滤阶段（用于 gRPC 转码感知流尾 `grpc-status` 与错误帧输出）。
    pub(crate) fn response_trailer_filter(
        self,
        upstream_trailers: &http::HeaderMap,
        ctx: &mut ProxyCtx,
    ) -> Option<bytes::Bytes> {
        match self {
            Self::GrpcTranscode => {
                GrpcTranscodeHandler::on_response_trailer_filter(ctx, upstream_trailers)
            }
            Self::Http | Self::Mcp | Self::Static => None,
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
            Self::Http | Self::Static | Self::GrpcTranscode => {
                if !info.responded {
                    respond_gateway_error(session, info.status_code, info.err_code, info.err_msg)
                        .await?;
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
                    respond_gateway_error(session, info.status_code, info.err_code, info.err_msg)
                        .await?;
                }
                Ok(())
            }
        }
    }
}
