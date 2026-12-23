//! 请求体过滤阶段共享执行器。
//!
//! # 设计原理（Why）
//! 普通 HTTP 转发与 MCP 控制面都需要执行路由挂载的 `request_body_filter` 插件链：
//! HTTP 转发按下游分块流式驱动，MCP 因子在解析 JSON-RPC 前必须拿到完整请求体，
//! 因此在控制面预读阶段以单个 `end_of_stream=true` 块驱动同一条插件链。
//! 将执行与短路/Fail-Closed 响应写回收敛到本模块，保证两种协议共享完全一致的
//! 插件错误策略、指标记账与本地响应插件装饰，避免 MCP 路由静默跳过安全插件。
//!
//! 协议分发层通过 [`ProxyCtx::mark_request_body_filters_applied`] 标记预执行结果：
//! MCP `tools/call` 进入转发阶段后不再对转换后的上游请求体重复执行插件链，
//! 仅由协议层注入最终上游请求体，防止验签/大小限制/转换类插件重复生效。

use std::borrow::Cow;

use bytes::Bytes;
use galax_plugin::{PluginCtx, PluginPhase};
use pingora::proxy::Session;

use super::ProxyErrorCode;
use super::RequestState;
use super::plugin_runner::{
    RequestPluginOutcome, RequestPluginShortCircuit, run_request_body_filters,
};
use super::short_circuit::{
    record_plugin_short_circuit, record_short_circuit, respond_decorated_short_circuit,
};
use crate::ProxyCtx;
use crate::metrics::GatewayMetrics;

/// 执行 `request_body_filter` 插件链并统一处理短路/Fail-Closed 结果。
///
/// 返回 `Err(ReadError)` 表示响应已完整写回或连接必须终止，调用方应直接向上传播。
pub(crate) async fn run_request_body_stage(
    metrics: &GatewayMetrics,
    session: &mut Session,
    body: &mut Option<Bytes>,
    end_of_stream: bool,
    ctx: &mut ProxyCtx,
) -> pingora::Result<()> {
    if ctx.request_body_filters_applied() {
        return Ok(());
    }
    let outcome = {
        let RequestState {
            core,
            plugin: plugin_state,
            matched_entry,
            cold,
            ..
        } = &mut ctx.state;
        let Some(matched) = matched_entry.as_ref() else {
            return Ok(());
        };
        let mut plugin_ctx = PluginCtx::new(
            RequestState::build_view(core, Some(matched), cold.as_deref()),
            plugin_state,
        );
        run_request_body_filters(
            session,
            body,
            end_of_stream,
            &matched.payload.plugins,
            &mut plugin_ctx,
            metrics,
        )
        .await
    };

    match outcome {
        RequestPluginOutcome::Continue => {
            if end_of_stream {
                ctx.mark_request_body_filters_applied();
            }
            Ok(())
        }
        RequestPluginOutcome::ShortCircuit(short_circuit) => {
            ctx.mark_request_body_filters_applied();
            respond_request_body_short_circuit(metrics, session, body, ctx, short_circuit).await
        }
        RequestPluginOutcome::Failed { index, error } => {
            ctx.mark_request_body_filters_applied();
            respond_request_body_failure(metrics, session, body, ctx, index, &error).await
        }
    }
}

/// 写回请求体插件短路响应。
async fn respond_request_body_short_circuit(
    metrics: &GatewayMetrics,
    session: &mut Session,
    body: &mut Option<Bytes>,
    ctx: &mut ProxyCtx,
    short_circuit: RequestPluginShortCircuit,
) -> pingora::Result<()> {
    let plugin_name = ctx
        .matched_entry
        .as_ref()
        .and_then(|matched| {
            matched
                .payload
                .plugins
                .phase_plugin(PluginPhase::RequestBodyFilter, short_circuit.index)
        })
        .map(|plugin| plugin.name())
        .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
    ctx.mark_short_circuit(short_circuit.status, plugin_name, short_circuit.reason);
    respond_decorated_short_circuit(
        session,
        ctx,
        short_circuit.status,
        short_circuit.body,
        short_circuit.headers.as_deref(),
    )
    .await?;
    record_plugin_short_circuit(metrics, ctx, session, plugin_name, short_circuit.status);
    *body = None;
    let _ = ctx.ensure_request_id();
    let request_id = ctx.request_id_display();
    let reason = ctx.lifecycle.short_circuit_reason().unwrap_or("未提供详情");
    log::warn!(
        "[{}] 插件 [{}] 在请求体阶段短路 (status={}),已终止请求转发 | 原因: {}",
        request_id,
        plugin_name,
        short_circuit.status,
        reason
    );
    Err(pingora::Error::new(pingora::ErrorType::ReadError))
}

/// 写回请求体插件 Fail-Closed 错误响应。
async fn respond_request_body_failure(
    metrics: &GatewayMetrics,
    session: &mut Session,
    body: &mut Option<Bytes>,
    ctx: &mut ProxyCtx,
    index: usize,
    error: &anyhow::Error,
) -> pingora::Result<()> {
    let plugin_name = ctx
        .matched_entry
        .as_ref()
        .and_then(|matched| {
            matched
                .payload
                .plugins
                .phase_plugin(PluginPhase::RequestBodyFilter, index)
        })
        .map(|plugin| plugin.name())
        .ok_or_else(|| ProxyErrorCode::RouteMissing.into_pingora_error())?;
    let _ = ctx.ensure_request_id();
    log::error!(
        "[{}] 插件 [name={}] 执行 request_body_filter 异常: {:?}",
        ctx.request_id_display(),
        plugin_name,
        error
    );
    ctx.mark_short_circuit(
        500,
        plugin_name,
        Some(Cow::Owned(format!("请求体插件执行异常: {error:?}"))),
    );
    const BODY_FAILURE_BODY: &str =
        r#"{"error":"Internal Server Error","message":"网关内部插件请求体处理失败"}"#;
    respond_decorated_short_circuit(
        session,
        ctx,
        500,
        bytes::Bytes::from_static(BODY_FAILURE_BODY.as_bytes()),
        None,
    )
    .await?;
    record_short_circuit(metrics, ctx, session, plugin_name, 500);
    *body = None;
    Err(pingora::Error::new(pingora::ErrorType::ReadError))
}
