use crate::body_collector::{BodyCollectStep, SharedRequestBody};
use crate::context::PluginCtx;
use crate::runtime::BodyMemoryBudget;
use crate::traits::{HookOutput, PluginAction};
use bytes::Bytes;
use pingora::proxy::Session;

/// 请求级共享请求体管线状态（类型化扩展，消除框架对具体请求体插件的字段硬编码）。
#[derive(Default)]
pub(crate) struct SharedBodyPipelineState {
    /// 来自请求头预检 `Content-Length` 的容量提示。
    capacity_hint: usize,
    /// 请求级共享完整请求体缓冲器。
    shared_request_body: Option<SharedRequestBody>,
    /// 已解析 JSON DOM 缓存及对应原始字节句柄。
    cached_request_json: Option<(Bytes, serde_json::Value)>,
}

/// 记录请求体容量提示，供共享缓冲器按需一次性预分配。
pub(crate) fn hint_request_body_capacity(ctx: &mut PluginCtx, hint: usize) {
    let state = ctx.extension_or_insert_with(SharedBodyPipelineState::default);
    if hint > state.capacity_hint {
        state.capacity_hint = hint;
    }
}

/// 驱动请求级共享完整 Body 收集器；跨插件复用同一份底层缓冲与全局内存配额。
pub(crate) fn drive_shared_request_body(
    ctx: &mut PluginCtx,
    max_size: usize,
    budget: BodyMemoryBudget,
    body: &mut Option<Bytes>,
    end_of_stream: bool,
) -> BodyCollectStep {
    let state = ctx.extension_or_insert_with(SharedBodyPipelineState::default);
    let hint = state.capacity_hint;
    let shared = state
        .shared_request_body
        .get_or_insert_with(|| SharedRequestBody::new(max_size, budget, hint));
    shared.drive_or_reject(max_size, body, end_of_stream)
}

/// 用转换后的新请求体刷新共享快照并释放原收集器租约，防止解压等场景双重计入全局预算。
pub(crate) fn replace_shared_request_body_and_release_reservation(
    ctx: &mut PluginCtx,
    updated: Bytes,
) {
    if let Some(state) = ctx.extension_mut::<SharedBodyPipelineState>()
        && let Some(shared) = state.shared_request_body.as_mut()
    {
        shared.replace_completed_and_release_reservation(updated);
    }
}

/// 缓存当前请求体对应的已解析 JSON DOM，供后续插件免重复反序列化复用。
pub(crate) fn set_cached_request_json(ctx: &mut PluginCtx, raw: Bytes, value: serde_json::Value) {
    let state = ctx.extension_or_insert_with(SharedBodyPipelineState::default);
    state.cached_request_json = Some((raw, value));
}

/// 若缓存命中且原始字节切片未变化，则取出 JSON DOM 所有权。
pub(crate) fn take_cached_request_json_if_matches(
    ctx: &mut PluginCtx,
    body: &Bytes,
) -> Option<serde_json::Value> {
    let state = ctx.extension_mut::<SharedBodyPipelineState>()?;
    let (cached_bytes, _) = state.cached_request_json.as_ref()?;
    if cached_bytes.as_ptr() == body.as_ptr() && cached_bytes.len() == body.len() {
        state.cached_request_json.take().map(|(_, val)| val)
    } else {
        None
    }
}

/// 标记发往上游前需要移除 `Content-Length`。
pub(crate) fn mark_strip_upstream_content_length(ctx: &mut PluginCtx) {
    ctx.upstream_header_directives_mut()
        .mark_strip_content_length();
}

/// 标记发往上游前需要移除 `Content-Encoding`。
pub(crate) fn mark_strip_upstream_content_encoding(ctx: &mut PluginCtx) {
    ctx.upstream_header_directives_mut()
        .mark_strip_content_encoding();
}

/// 当前请求是否已由解压插件登记剥离上游 `Content-Encoding`。
pub(crate) fn strips_upstream_content_encoding(ctx: &PluginCtx) -> bool {
    ctx.upstream_header_directives().strip_content_encoding()
}

/// JSON 请求体流式收集前置预检参数。
pub(super) struct JsonBodyPreflightOptions {
    pub max_body_size: usize,
    pub skip_non_identity_encoding: bool,
    pub strip_content_length: bool,
}

/// 在 `request_filter` 阶段统一执行 JSON 请求体插件的头部预检、容量提示与上游长度剥离标记。
///
/// # 设计原理（Why）
/// - 统一收口压缩编码判定（若前置已登记 `RequestDecompression` 解压，仍允许后续
///   JSON 插件校验/转换）与 `Content-Length` 预检；
/// - 严禁按 HTTP 方法或客户端 `Content-Type` 跳过请求体插件：`DELETE` 等方法允许携带
///   请求体，伪造 `Content-Type: text/plain` 更不能成为绕过 Schema 校验/转换的手段，
///   是否真正有请求体由后续 `request_body_filter` 的实际数据块决定；
/// - 仅通过请求级类型化扩展记录容量提示与上游头剥离指令，严禁直接从
///   下游 `session.req_header_mut()` 移除 `Content-Length`——否则 Pingora 会延迟初始化
///   `BodyReader(0)` 并以 `Sent data after end of body` 拒绝后续分块。
pub(super) fn prepare_json_body_pipeline(
    session: &Session,
    ctx: &mut PluginCtx,
    opts: JsonBodyPreflightOptions,
) -> Result<bool, PluginAction> {
    let req_header = session.req_header();
    if opts.skip_non_identity_encoding
        && !strips_upstream_content_encoding(ctx)
        && crate::is_non_identity_content_encoding(&req_header.headers)
    {
        return Ok(false);
    }

    if let Some(reject) = crate::check_content_length_limit(&req_header.headers, opts.max_body_size)
    {
        return Err(reject);
    }

    let content_length = crate::parse_content_length(&req_header.headers);
    if content_length == Some(0) {
        return Ok(false);
    }

    if let Some(hint) = content_length {
        hint_request_body_capacity(ctx, hint);
    }
    if opts.strip_content_length {
        mark_strip_upstream_content_length(ctx);
    }

    Ok(true)
}

/// 流式请求体单步驱动结果。
pub(super) enum SharedBodyChunkOutcome {
    Buffering,
    Empty,
    ShortCircuit(PluginAction),
    Ready(Bytes),
}

/// 统一驱动请求级共享 `SharedRequestBody`，并将中间块/空 Body/拒断归口处理。
pub(super) fn drive_shared_body_chunk(
    plugin_name: &'static str,
    max_body_size: usize,
    budget: &BodyMemoryBudget,
    ctx: &mut PluginCtx,
    body: &mut Option<Bytes>,
    end_of_stream: bool,
) -> SharedBodyChunkOutcome {
    let _ = plugin_name;
    match drive_shared_request_body(ctx, max_body_size, budget.clone(), body, end_of_stream) {
        BodyCollectStep::Buffering => SharedBodyChunkOutcome::Buffering,
        BodyCollectStep::ShortCircuit(action) => SharedBodyChunkOutcome::ShortCircuit(action),
        BodyCollectStep::Completed(bytes) if bytes.is_empty() => SharedBodyChunkOutcome::Empty,
        BodyCollectStep::Completed(bytes) => SharedBodyChunkOutcome::Ready(bytes),
    }
}

/// 统一处理异步 `request_body_filter` 插件的阻塞线程池卸载（`spawn_blocking`）与本地快路径执行。
///
/// 收敛 `Waf`、`RequestValidator`、`RequestTransform`、`RequestDecompression` 中重复的
/// `offload` 判定、`HookOutput::pending`、`JoinError -> PluginError` 转换与同步分支回落逻辑。
pub(super) fn run_with_offload<'a, T, FWork, FApply>(
    plugin_name: &'static str,
    op_label: &'static str,
    offload: bool,
    work: FWork,
    apply: FApply,
) -> HookOutput<'a, PluginAction>
where
    T: Send + 'static,
    FWork: FnOnce() -> T + Send + 'static,
    FApply: FnOnce(T) -> PluginAction + Send + 'a,
{
    if offload {
        return HookOutput::pending(async move {
            let result = tokio::task::spawn_blocking(work)
                .await
                .map_err(|error| crate::PluginError::execution(plugin_name, op_label, error))?;
            Ok(apply(result))
        });
    }
    HookOutput::Ready(Ok(apply(work())))
}

/// 同步响应体过滤阶段的条件 `block_in_place` 让渡辅助（仅在多线程 Tokio 运行时且超过阈值时让出 Worker）。
pub(super) fn run_sync_with_block_in_place<R>(
    input_len: usize,
    threshold: usize,
    work: impl FnOnce() -> R,
) -> R {
    if input_len > threshold
        && tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            )
        })
    {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

#[cfg(test)]
mod tests {
    use crate::context::{PluginCtx, PluginState, RequestCoreView};
    use crate::impls::request_transform::{RequestTransformConfig, RequestTransformPlugin};
    use crate::impls::request_validator::{RequestValidatorConfig, RequestValidatorPlugin};
    use crate::impls::transform_ops::TransformOp;
    use crate::impls::waf::{WafConfig, WafMode, WafPlugin};
    use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
    use crate::traits::{GatewayPlugin, PluginAction};
    use bytes::Bytes;

    #[tokio::test]
    async fn test_shared_body_pipeline_waf_validator_transform_single_budget_and_pingora_eof_contract()
     {
        let budget = BodyMemoryBudget::new(64);
        let ctx_build = PluginBuildContext::new(None).with_body_budget(budget.clone());

        let waf = WafPlugin::with_context(
            WafConfig {
                mode: WafMode::Block,
                rules: vec![],
                reject_status: 403,
                inspect_body: true,
                body_limit: 1024,
                ..WafConfig::default()
            },
            &ctx_build,
        )
        .unwrap();

        let validator = RequestValidatorPlugin::with_context(
            RequestValidatorConfig {
                schema: serde_json::json!({
                    "type": "object",
                    "required": ["name"]
                }),
                reject_status: 400,
                verbose_error: false,
                max_body_size: 1024,
            },
            &ctx_build,
        )
        .unwrap();

        let transform = RequestTransformPlugin::with_context(
            RequestTransformConfig {
                operations: vec![TransformOp::Set {
                    path: "$.role".to_string(),
                    value: serde_json::json!("admin"),
                }],
                max_body_size: 1024,
                sm4_headers: Vec::new(),
            },
            &ctx_build,
        )
        .unwrap();

        // 构造真实 POST JSON 请求头：验证不篡改下游 Content-Length，同时共享单份 BodyBufferCollector 与配额
        let raw_req = b"POST /api/users HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/json\r\nContent-Length: 16\r\n\r\n";
        let mut session = crate::impls::test_support::mock_session(raw_req).await;
        let mut pctx_state = PluginState::with_active_slot(0);
        let mut pctx = PluginCtx::new(RequestCoreView::default(), &mut pctx_state);

        for (slot, plugin) in [
            &waf as &dyn GatewayPlugin,
            &validator as &dyn GatewayPlugin,
            &transform as &dyn GatewayPlugin,
        ]
        .into_iter()
        .enumerate()
        {
            pctx.set_active_slot(slot);
            let act = plugin
                .request_filter(&mut session, &mut pctx)
                .resolve()
                .await
                .unwrap();
            assert_eq!(act, PluginAction::Continue);
        }
        assert!(
            session
                .req_header()
                .headers
                .get(http::header::CONTENT_LENGTH)
                .is_some(),
            "不得从下游 Session 删除 Content-Length，避免破坏 Pingora BodyReader"
        );
        assert!(pctx.upstream_header_directives().strip_content_length());

        // 分块 1：由第一个插件（Waf）收入共享缓冲器，后序插件见到占位空 Bytes 且零重复分配/扣费
        let mut body = Some(Bytes::from_static(b"{\"name\":"));
        for (slot, plugin) in [
            &waf as &dyn GatewayPlugin,
            &validator as &dyn GatewayPlugin,
            &transform as &dyn GatewayPlugin,
        ]
        .into_iter()
        .enumerate()
        {
            pctx.set_active_slot(slot);
            let act = plugin
                .request_body_filter(&mut session, &mut body, false, &mut pctx)
                .resolve()
                .await
                .unwrap();
            assert_eq!(act, PluginAction::Continue);
            assert!(
                body.as_ref().is_some_and(Bytes::is_empty),
                "非 EOF 中间分块必须保持 Some(空 Bytes) 以满足 Pingora 流控契约"
            );
        }
        assert_eq!(
            budget.used_bytes(),
            16,
            "共享缓冲按 Content-Length 容量提示预分配 16 字节并计入全局预算，后续分块不重复扣费"
        );

        // 分块 2（EOF）：Waf 扫描 -> Validator 校验并缓存 DOM -> Transform 零重解析写回
        body = Some(Bytes::from_static(b"\"alice\"}"));
        for (slot, plugin) in [
            &waf as &dyn GatewayPlugin,
            &validator as &dyn GatewayPlugin,
            &transform as &dyn GatewayPlugin,
        ]
        .into_iter()
        .enumerate()
        {
            pctx.set_active_slot(slot);
            let act = plugin
                .request_body_filter(&mut session, &mut body, true, &mut pctx)
                .resolve()
                .await
                .unwrap();
            assert_eq!(act, PluginAction::Continue);
        }
        assert_eq!(
            budget.used_bytes(),
            16,
            "流结束时三插件合计仍只占用单份请求体全局内存配额，不因分块追加重复计费"
        );
        let parsed: serde_json::Value = serde_json::from_slice(body.as_ref().unwrap()).unwrap();
        assert_eq!(parsed["name"], "alice");
        assert_eq!(parsed["role"], "admin");
    }
}
