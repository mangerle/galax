use crate::body_collector::{BodyBufferCollector, BodyCollectStep};
use crate::runtime::BodyBudgetCell;
use crate::traits::PluginAction;
use bytes::Bytes;
use pingora::proxy::Session;

/// JSON 请求体流式收集前置预检参数。
pub(super) struct JsonBodyPreflightOptions {
    pub plugin_name: &'static str,
    pub max_body_size: usize,
    pub skip_non_identity_encoding: bool,
    pub strip_content_length: bool,
}

/// 在 `request_filter` 阶段统一执行 JSON 请求体插件的头部预检并构造带容量提示的缓冲收集器。
///
/// # 设计原理（Why）
/// `RequestValidator`、`RequestTransform` 等基于 JSON DOM 的请求体插件具有完全一致的
/// 方法过滤、压缩编码判定、`Content-Length` 预检与缓冲容量初始化逻辑；抽取公共辅助可消除
/// 重复样板，并借 `Content-Length` 预分配收集器容量减少分块扩容次数。
pub(super) fn prepare_json_body_collector(
    session: &mut Session,
    budget: &BodyBudgetCell,
    opts: JsonBodyPreflightOptions,
) -> Result<Option<BodyBufferCollector>, PluginAction> {
    let req_header = session.req_header();
    if crate::is_no_body_method(&req_header.method)
        || (opts.skip_non_identity_encoding
            && crate::is_non_identity_content_encoding(&req_header.headers))
        || !crate::is_json_content_type(&req_header.headers)
    {
        return Ok(None);
    }

    if let Some(reject) =
        crate::check_content_length_limit(opts.plugin_name, &req_header.headers, opts.max_body_size)
    {
        return Err(reject);
    }

    let capacity_hint = crate::parse_content_length(&req_header.headers).unwrap_or(0);
    if opts.strip_content_length {
        let _ = session
            .req_header_mut()
            .remove_header(http::header::CONTENT_LENGTH.as_str());
    }

    Ok(Some(BodyBufferCollector::with_budget_and_capacity(
        opts.max_body_size,
        budget.get(),
        capacity_hint,
    )))
}

/// 流式请求体单步驱动结果。
pub(super) enum JsonBodyChunkOutcome {
    Buffering,
    Empty,
    ShortCircuit(PluginAction),
    Ready(Bytes),
}

/// 统一驱动 `BodyBufferCollector` 并将空 Body / 中间块 / 拒断归口处理。
pub(super) fn drive_json_body_chunk(
    plugin_name: &'static str,
    collector: &mut BodyBufferCollector,
    body: &mut Option<Bytes>,
    end_of_stream: bool,
) -> JsonBodyChunkOutcome {
    match collector.drive_or_reject(plugin_name, body, end_of_stream) {
        BodyCollectStep::Buffering => JsonBodyChunkOutcome::Buffering,
        BodyCollectStep::ShortCircuit(action) => JsonBodyChunkOutcome::ShortCircuit(action),
        BodyCollectStep::Completed(bytes) if bytes.is_empty() => JsonBodyChunkOutcome::Empty,
        BodyCollectStep::Completed(bytes) => JsonBodyChunkOutcome::Ready(bytes),
    }
}
