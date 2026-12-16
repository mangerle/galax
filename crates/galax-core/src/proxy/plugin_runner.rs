//! 插件流水线执行器。
//!
//! 该模块统一处理插件阶段顺序、同步/异步 HookOutput 解析与错误策略，
//! 避免请求、请求体、响应头和响应体阶段各自维护一套循环与错误分支。

use std::borrow::Cow;

use bytes::Bytes;
use galax_plugin::{
    CompiledPluginPipeline, HookOutput, PluginAction, PluginCtx, PluginPhase, ResponseBodyAction,
    ShortCircuitHeaders,
};
use pingora::http::ResponseHeader;
use pingora::proxy::Session;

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

/// 执行 `request_filter` 插件链。
pub(crate) async fn run_request_filters(
    session: &mut Session,
    pipeline: &CompiledPluginPipeline,
    ctx: &mut PluginCtx,
) -> RequestPluginOutcome {
    for (index, entry) in pipeline.request_filters.iter().enumerate() {
        ctx.set_active_slot(entry.slot);
        let result = match entry.plugin.request_filter(session, ctx) {
            HookOutput::Ready(result) => result,
            HookOutput::Pending(future) => future.await,
        };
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
                if entry
                    .plugin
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
                    entry.plugin.name(),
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
    ctx: &mut PluginCtx,
) -> RequestPluginOutcome {
    for (index, entry) in pipeline.request_body_filters.iter().enumerate() {
        ctx.set_active_slot(entry.slot);
        let result = match entry
            .plugin
            .request_body_filter(session, body, end_of_stream, ctx)
        {
            HookOutput::Ready(result) => result,
            HookOutput::Pending(future) => future.await,
        };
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
                if entry
                    .plugin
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
                    entry.plugin.name(),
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
    ctx: &mut PluginCtx,
) -> pingora::Result<()> {
    for entry in pipeline.response_filters.iter() {
        ctx.set_active_slot(entry.slot);
        if let Err(plugin_error) = entry
            .plugin
            .response_filter(session, upstream_response, ctx)
        {
            if entry
                .plugin
                .error_policy(PluginPhase::ResponseFilter)
                .should_abort()
            {
                log::error!(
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
    ctx: &mut PluginCtx,
) -> Option<ResponseBodyFailure> {
    for (index, entry) in pipeline.response_body_filters.iter().enumerate() {
        ctx.set_active_slot(entry.slot);
        match entry
            .plugin
            .response_body_filter(session, body, end_of_stream, ctx)
        {
            Ok(ResponseBodyAction::Continue) => {}
            Ok(ResponseBodyAction::Truncate { reason }) => {
                return Some(ResponseBodyFailure {
                    plugin_index: index,
                    reason,
                });
            }
            Err(error) => {
                if entry
                    .plugin
                    .error_policy(PluginPhase::ResponseBodyFilter)
                    .should_abort()
                {
                    log::error!(
                        "插件 [name={}] 执行 response_body_filter 失败，按 Fail-Closed 策略截断响应: {:?}",
                        entry.plugin.name(),
                        error
                    );
                    return Some(ResponseBodyFailure {
                        plugin_index: index,
                        reason: Cow::Owned(format!("响应体插件执行失败: {error}")),
                    });
                }
                log::warn!(
                    "插件 [name={}] 执行 response_body_filter 失败，按 Fail-Open 策略跳过: {:?}",
                    entry.plugin.name(),
                    error
                );
            }
        }
    }
    None
}
