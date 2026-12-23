//! 插件流水线执行器。
//!
//! 该模块统一处理插件阶段顺序、同步/异步 HookOutput 解析与错误策略，
//! 避免请求、请求体、响应头和响应体阶段各自维护一套循环与错误分支。

use std::borrow::Cow;
use std::time::Instant;

use bytes::Bytes;
use galax_common::tap::TapPluginTiming;
use galax_plugin::{
    CompiledPluginPipeline, HookOutput, PluginAction, PluginCtx, PluginPhase, ResponseBodyAction,
    ShortCircuitHeaders,
};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;

use crate::metrics::GatewayMetrics;

/// 请求类插件抛出的短路动作。
pub(crate) struct RequestPluginShortCircuit {
    pub index: usize,
    pub status: u16,
    pub body: Bytes,
    pub headers: Option<ShortCircuitHeaders>,
    pub reason: Option<Cow<'static, str>>,
}

/// 请求类插件阶段的执行结果。
pub(crate) enum RequestPluginOutcome {
    /// 所有插件均放行。
    Continue,
    /// 某个插件短路请求。
    ShortCircuit(RequestPluginShortCircuit),
    /// 某个 Fail-Closed 插件执行失败。
    Failed { index: usize, error: anyhow::Error },
}

/// 执行 `request_filter` 插件链（同步上报 Prometheus 耗时直方图；开启 tap 时复用同一时间戳）。
pub(crate) async fn run_request_filters(
    session: &mut Session,
    pipeline: &CompiledPluginPipeline,
    ctx: &mut PluginCtx<'_>,
    metrics: &GatewayMetrics,
    mut tap_timings: Option<&mut Vec<TapPluginTiming>>,
) -> RequestPluginOutcome {
    for (index, (slot, plugin)) in pipeline
        .phase_plugins(PluginPhase::RequestFilter)
        .enumerate()
    {
        ctx.set_active_slot(slot);
        let t0 = Instant::now();
        let result = match plugin.request_filter(session, ctx) {
            HookOutput::Ready(result) => result,
            HookOutput::Pending(future) => future.await,
        };
        let elapsed = t0.elapsed();
        let outcome_label = match &result {
            Ok(PluginAction::Continue) => "ok",
            Ok(PluginAction::ShortCircuit { .. }) => "short_circuit",
            Err(_) => "error",
        };
        metrics.observe_plugin_execution(plugin.name(), "request_filter", outcome_label, elapsed);
        if let Some(timings) = tap_timings.as_deref_mut() {
            crate::tap::TapProfiler::record_plugin_timing(
                timings,
                plugin.name(),
                "request_filter",
                t0,
            );
        }
        match result {
            Ok(PluginAction::Continue) => {}
            Ok(PluginAction::ShortCircuit {
                status,
                body,
                headers,
                reason,
            }) => {
                return RequestPluginOutcome::ShortCircuit(RequestPluginShortCircuit {
                    index,
                    status,
                    body,
                    headers,
                    reason,
                });
            }
            Err(error) => {
                if plugin
                    .error_policy(PluginPhase::RequestFilter)
                    .should_abort()
                {
                    return RequestPluginOutcome::Failed {
                        index,
                        error: anyhow::Error::from(error),
                    };
                }
                log::warn!(
                    "插件 [{}] 请求过滤失败，按 Fail-Open 策略跳过: {:?}",
                    plugin.name(),
                    error
                );
            }
        }
    }
    RequestPluginOutcome::Continue
}

/// 执行 `request_body_filter` 插件链。
pub(crate) async fn run_request_body_filters(
    session: &mut Session,
    body: &mut Option<Bytes>,
    end_of_stream: bool,
    pipeline: &CompiledPluginPipeline,
    ctx: &mut PluginCtx<'_>,
    metrics: &GatewayMetrics,
) -> RequestPluginOutcome {
    for (index, (slot, plugin)) in pipeline
        .phase_plugins(PluginPhase::RequestBodyFilter)
        .enumerate()
    {
        ctx.set_active_slot(slot);
        let t0 = Instant::now();
        let result = match plugin.request_body_filter(session, body, end_of_stream, ctx) {
            HookOutput::Ready(result) => result,
            HookOutput::Pending(future) => future.await,
        };
        let outcome_label = match &result {
            Ok(PluginAction::Continue) => "ok",
            Ok(PluginAction::ShortCircuit { .. }) => "short_circuit",
            Err(_) => "error",
        };
        metrics.observe_plugin_execution(
            plugin.name(),
            "request_body_filter",
            outcome_label,
            t0.elapsed(),
        );
        match result {
            Ok(PluginAction::Continue) => {}
            Ok(PluginAction::ShortCircuit {
                status,
                body,
                headers,
                reason,
            }) => {
                return RequestPluginOutcome::ShortCircuit(RequestPluginShortCircuit {
                    index,
                    status,
                    body,
                    headers,
                    reason,
                });
            }
            Err(error) => {
                if plugin
                    .error_policy(PluginPhase::RequestBodyFilter)
                    .should_abort()
                {
                    return RequestPluginOutcome::Failed {
                        index,
                        error: anyhow::Error::from(error),
                    };
                }
                log::warn!(
                    "插件 [{}] 请求体过滤失败，按 Fail-Open 策略跳过: {:?}",
                    plugin.name(),
                    error
                );
            }
        }
    }
    RequestPluginOutcome::Continue
}

/// 执行 `response_filter` 插件链（全同步，避免生成冗余异步状态机）。
pub(crate) fn run_response_filters(
    session: &mut Session,
    upstream_response: &mut ResponseHeader,
    pipeline: &CompiledPluginPipeline,
    ctx: &mut PluginCtx<'_>,
    metrics: &GatewayMetrics,
) -> pingora::Result<()> {
    run_response_filter_slots(
        session,
        upstream_response,
        pipeline.phase_plugins(PluginPhase::ResponseFilter),
        ctx,
        Some(metrics),
    )
}

/// 仅执行声明支持本地响应的 `response_filter` 插件（如 CORS、RequestId、DebugHeaders）。
pub(crate) fn run_local_response_filters(
    session: &mut Session,
    local_response: &mut ResponseHeader,
    pipeline: &CompiledPluginPipeline,
    ctx: &mut PluginCtx<'_>,
) -> pingora::Result<()> {
    run_response_filter_slots(
        session,
        local_response,
        pipeline.local_response_plugins(),
        ctx,
        None,
    )
}

/// 按给定槽位迭代器驱动 `response_filter` 钩子并统一处理 Fail-Closed / Fail-Open 策略。
fn run_response_filter_slots<'a>(
    session: &mut Session,
    response_header: &mut ResponseHeader,
    plugins: impl Iterator<Item = (usize, &'a std::sync::Arc<dyn galax_plugin::GatewayPlugin>)>,
    ctx: &mut PluginCtx<'_>,
    metrics: Option<&GatewayMetrics>,
) -> pingora::Result<()> {
    for (slot, plugin) in plugins {
        ctx.set_active_slot(slot);
        let t0 = metrics.map(|_| Instant::now());
        let res = plugin.response_filter(session, response_header, ctx);
        if let (Some(m), Some(start)) = (metrics, t0) {
            let outcome_label = if res.is_ok() { "ok" } else { "error" };
            m.observe_plugin_execution(
                plugin.name(),
                "response_filter",
                outcome_label,
                start.elapsed(),
            );
        }
        if let Err(plugin_error) = res {
            if plugin
                .error_policy(PluginPhase::ResponseFilter)
                .should_abort()
            {
                // 遵守禁止双重记录原则：直接携带上下文向上抛出，由顶层 error_handler 统一记录。
                return Err(pingora::Error::because(
                    pingora::ErrorType::InternalError,
                    format!("后置插件 [{}] 按 Fail-Closed 策略终止响应", plugin.name()),
                    anyhow::Error::from(plugin_error),
                ));
            }
            log::warn!(
                "后置插件 [{}] 执行失败，按 Fail-Open 策略跳过: {:?}",
                plugin.name(),
                plugin_error
            );
        }
    }
    Ok(())
}

/// 响应体插件触发的截断结果。
pub(crate) struct ResponseBodyFailure {
    pub plugin_index: usize,
    pub reason: Cow<'static, str>,
}

/// 执行 `response_body_filter` 插件链。
pub(crate) fn run_response_body_filters(
    session: &mut Session,
    body: &mut Option<Bytes>,
    end_of_stream: bool,
    pipeline: &CompiledPluginPipeline,
    ctx: &mut PluginCtx<'_>,
    metrics: &GatewayMetrics,
) -> Option<ResponseBodyFailure> {
    for (index, (slot, plugin)) in pipeline
        .phase_plugins(PluginPhase::ResponseBodyFilter)
        .enumerate()
    {
        ctx.set_active_slot(slot);
        let t0 = Instant::now();
        let res = plugin.response_body_filter(session, body, end_of_stream, ctx);
        let outcome_label = match &res {
            Ok(ResponseBodyAction::Continue) => "ok",
            Ok(ResponseBodyAction::Truncate { .. }) => "short_circuit",
            Err(_) => "error",
        };
        metrics.observe_plugin_execution(
            plugin.name(),
            "response_body_filter",
            outcome_label,
            t0.elapsed(),
        );
        match res {
            Ok(ResponseBodyAction::Continue) => {}
            Ok(ResponseBodyAction::Truncate { reason }) => {
                return Some(ResponseBodyFailure {
                    plugin_index: index,
                    reason,
                });
            }
            Err(error) => {
                if plugin
                    .error_policy(PluginPhase::ResponseBodyFilter)
                    .should_abort()
                {
                    // 遵守禁止双重记录原则：交由 handler.rs 统一输出截断日志。
                    return Some(ResponseBodyFailure {
                        plugin_index: index,
                        reason: Cow::Owned(format!("响应体插件执行失败: {error}")),
                    });
                }
                log::warn!(
                    "插件 [name={}] 执行 response_body_filter 失败，按 Fail-Open 策略跳过: {:?}",
                    plugin.name(),
                    error
                );
            }
        }
    }
    None
}
