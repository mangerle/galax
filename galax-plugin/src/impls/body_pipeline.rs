use crate::body_collector::BodyCollectStep;
use crate::context::PluginCtx;
use crate::runtime::BodyBudgetCell;
use crate::traits::{HookOutput, PluginAction};
use bytes::Bytes;
use pingora::proxy::Session;

/// JSON 请求体流式收集前置预检参数。
pub(super) struct JsonBodyPreflightOptions {
    pub plugin_name: &'static str,
    pub max_body_size: usize,
    pub skip_non_identity_encoding: bool,
    pub strip_content_length: bool,
}

/// 在 `request_filter` 阶段统一执行 JSON 请求体插件的头部预检、容量提示与上游长度剥离标记。
///
/// # 设计原理（Why）
/// - 统一收口方法过滤、压缩编码判定（若前置已登记 `RequestDecompression` 解压，仍允许后续
///   JSON 插件校验/转换）与 `Content-Length` 预检；
/// - 仅在 `PluginCtx` 记录容量提示与 `strip_upstream_content_length` 延迟标记，严禁直接从
///   下游 `session.req_header_mut()` 移除 `Content-Length`——否则 Pingora 会延迟初始化
///   `BodyReader(0)` 并以 `Sent data after end of body` 拒绝后续分块。
pub(super) fn prepare_json_body_pipeline(
    session: &Session,
    ctx: &mut PluginCtx,
    opts: JsonBodyPreflightOptions,
) -> Result<bool, PluginAction> {
    let req_header = session.req_header();
    if crate::is_no_body_method(&req_header.method)
        || (opts.skip_non_identity_encoding
            && !ctx.strip_upstream_content_encoding
            && crate::is_non_identity_content_encoding(&req_header.headers))
        || !crate::is_json_content_type(&req_header.headers)
    {
        return Ok(false);
    }

    if let Some(reject) =
        crate::check_content_length_limit(opts.plugin_name, &req_header.headers, opts.max_body_size)
    {
        return Err(reject);
    }

    let content_length = crate::parse_content_length(&req_header.headers);
    if content_length == Some(0) {
        return Ok(false);
    }

    if let Some(hint) = content_length {
        ctx.hint_request_body_capacity(hint);
    }
    if opts.strip_content_length {
        ctx.strip_upstream_content_length = true;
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

pub(super) type JsonBodyChunkOutcome = SharedBodyChunkOutcome;

/// 统一驱动请求级共享 `SharedRequestBody`，并将中间块/空 Body/拒断归口处理。
pub(super) fn drive_shared_body_chunk(
    plugin_name: &'static str,
    max_body_size: usize,
    budget: &BodyBudgetCell,
    ctx: &mut PluginCtx,
    body: &mut Option<Bytes>,
    end_of_stream: bool,
) -> SharedBodyChunkOutcome {
    match ctx.drive_shared_request_body(
        plugin_name,
        max_body_size,
        budget.get(),
        body,
        end_of_stream,
    ) {
        BodyCollectStep::Buffering => SharedBodyChunkOutcome::Buffering,
        BodyCollectStep::ShortCircuit(action) => SharedBodyChunkOutcome::ShortCircuit(action),
        BodyCollectStep::Completed(bytes) if bytes.is_empty() => SharedBodyChunkOutcome::Empty,
        BodyCollectStep::Completed(bytes) => SharedBodyChunkOutcome::Ready(bytes),
    }
}

/// JSON 请求体流式收集别名（复用 [`drive_shared_body_chunk`] 消除重名逻辑）。
#[inline]
pub(super) fn drive_shared_json_body_chunk(
    plugin_name: &'static str,
    max_body_size: usize,
    budget: &BodyBudgetCell,
    ctx: &mut PluginCtx,
    body: &mut Option<Bytes>,
    end_of_stream: bool,
) -> JsonBodyChunkOutcome {
    drive_shared_body_chunk(plugin_name, max_body_size, budget, ctx, body, end_of_stream)
}

/// 统一处理异步 `request_body_filter` 插件的阻塞线程池卸载（`spawn_blocking`）与本地快路径执行。
///
/// 收敛 `WafLite`、`RequestValidator`、`RequestTransform`、`RequestDecompression` 中重复的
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
            let result = tokio::task::spawn_blocking(work).await.map_err(|error| {
                crate::PluginError::from_anyhow(plugin_name, op_label, anyhow::Error::new(error))
            })?;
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
    use crate::context::PluginCtx;
    use crate::impls::request_transform::{RequestTransformConfig, RequestTransformPlugin};
    use crate::impls::request_validator::{RequestValidatorConfig, RequestValidatorPlugin};
    use crate::impls::transform_ops::TransformOp;
    use crate::impls::waf_lite::{WafLiteConfig, WafLitePlugin, WafMode};
    use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
    use crate::traits::{GatewayPlugin, PluginAction};
    use bytes::Bytes;

    #[tokio::test]
    async fn test_shared_body_pipeline_waf_validator_transform_single_budget_and_pingora_eof_contract()
     {
        let budget = BodyMemoryBudget::new(64);
        let ctx_build = PluginBuildContext::new(None).with_body_budget(budget.clone());

        let waf = WafLitePlugin::new(WafLiteConfig {
            mode: WafMode::Block,
            rules: vec![],
            reject_status: 403,
            inspect_body: true,
            body_limit: 1024,
        })
        .unwrap();
        waf.attach_build_context(&ctx_build);

        let validator = RequestValidatorPlugin::new(RequestValidatorConfig {
            schema: serde_json::json!({
                "type": "object",
                "required": ["name"]
            }),
            reject_status: 400,
            verbose_error: false,
            max_body_size: 1024,
        })
        .unwrap();
        validator.attach_build_context(&ctx_build);

        let transform = RequestTransformPlugin::new(RequestTransformConfig {
            operations: vec![TransformOp::Set {
                path: "$.role".to_string(),
                value: serde_json::json!("admin"),
            }],
            max_body_size: 1024,
        })
        .unwrap();
        transform.attach_build_context(&ctx_build);

        // 构造真实 POST JSON 请求头：验证不篡改下游 Content-Length，同时共享单份 BodyBufferCollector 与配额
        let raw_req = b"POST /api/users HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/json\r\nContent-Length: 16\r\n\r\n";
        let mut session = crate::impls::test_support::mock_session(raw_req).await;
        let mut pctx = PluginCtx::default();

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
        assert!(pctx.strip_upstream_content_length);

        // 分块 1：由第一个插件（WafLite）收入共享缓冲器，后序插件见到占位空 Bytes 且零重复分配/扣费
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
            8,
            "三插件共享缓冲，仅按单份字节占用全局预算"
        );

        // 分块 2（EOF）：WafLite 扫描 -> Validator 校验并缓存 DOM -> Transform 零重解析写回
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
            "流结束时三插件合计仍只占用单份请求体全局内存配额"
        );
        let parsed: serde_json::Value = serde_json::from_slice(body.as_ref().unwrap()).unwrap();
        assert_eq!(parsed["name"], "alice");
        assert_eq!(parsed["role"], "admin");
    }
}
