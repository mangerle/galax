//! HTTP 协议代理执行器：实现普通 HTTP/WebSocket 路由的选点、请求/响应流式过滤与错误处理。
//!
//! # 设计原理（Why）
//! [`HttpExecutor`] 仅承载 HTTP 协议专属逻辑；协议无关的插件流水线与协议分发由
//! [`super::executor::RouteExecutor`] 统一调度，MCP 协议由 `mcp` 模块实现，避免单文件
//! 同时维护两套协议与分发骨架。

use std::time::Duration;

use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use super::ProxyErrorCode;
use super::request_body::run_request_body_stage;
use super::short_circuit::record_plugin_short_circuit;
use crate::ProxyCtx;
use crate::engine::ProxyEngine;
use galax_plugin::PluginPhase;

/// HTTP/WebSocket 路由协议执行器。
pub(super) struct HttpExecutor;

impl HttpExecutor {
    /// 挑选负载节点或直连目标并交由统一管线构建 [`HttpPeer`]。
    pub(super) async fn upstream_peer(
        engine: &ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        let is_ws = ctx.is_websocket();
        engine
            .resolve_compiled_upstream_peer(session, ctx, None, is_ws)
            .await
    }

    /// 响应头阶段 HTTP 专属副作用：WebSocket 101 升级时计入活跃连接指标。
    pub(super) fn on_response_header(engine: &ProxyEngine, ctx: &mut ProxyCtx) {
        if ctx.is_websocket() && ctx.upstream_status() == Some(101) && !ctx.ws_active_counted() {
            engine.resources.metrics.ws_active_connections.inc();
            ctx.mark_ws_active_counted();
        }
    }

    /// 下游请求体流式过滤阶段。
    pub(super) async fn request_body_filter(
        engine: &ProxyEngine,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        run_request_body_stage(&engine.resources.metrics, session, body, end_of_stream, ctx).await
    }

    /// 上游响应体流式过滤阶段。
    pub(super) fn response_body_filter(
        engine: &ProxyEngine,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Option<Duration>> {
        let failure = ctx
            .with_plugin_ctx(|plugins, plugin_ctx| {
                super::plugin_runner::run_response_body_filters(
                    session,
                    body,
                    end_of_stream,
                    plugins,
                    plugin_ctx,
                )
            })
            .flatten();

        let Some(failure) = failure else {
            return Ok(None);
        };
        let plugin_name = ctx
            .matched_entry
            .as_ref()
            .and_then(|matched| {
                matched
                    .payload
                    .plugins
                    .phase_plugin(PluginPhase::ResponseBodyFilter, failure.plugin_index)
            })
            .map(|plugin| plugin.name())
            .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
        *body = None;
        let status = ctx.upstream_status().unwrap_or(502);
        ctx.mark_response_body_truncated(status, plugin_name, Some(failure.reason));
        record_plugin_short_circuit(&engine.resources.metrics, ctx, session, plugin_name, status);
        let _ = ctx.ensure_request_id();
        let request_id = ctx.request_id_str();
        let reason = ctx.short_circuit_reason().unwrap_or("未提供详情");
        log::warn!(
            "[{}] 插件 [{}] 在响应体阶段截断(status={}),已终止响应 | 原因: {}",
            request_id,
            plugin_name,
            status,
            reason
        );
        Err(pingora::Error::new(pingora::ErrorType::ReadError))
    }
}
