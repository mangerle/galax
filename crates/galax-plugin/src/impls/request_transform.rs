use super::transform_ops::{CompiledTransformOp, try_compile_transforms};
use super::transform_patch::{StreamingPatchPlan, apply_patch_or_dom};
use crate::context::PluginCtx;
use crate::impls::body_pipeline::{
    JsonBodyPreflightOptions, SharedBodyChunkOutcome, drive_shared_body_chunk,
    prepare_json_body_pipeline, take_cached_request_json_if_matches,
};
use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use bytes::Bytes;
use pingora::proxy::Session;
use std::sync::Arc;

pub use galax_plugin_schema::request_transform::*;

/// 暂存在插件槽位状态中的转换激活标记（零大小零堆分配）
pub(crate) struct RequestTransformState;

/// 异步卸载阈值：请求体超过 16KB 时移交 `spawn_blocking` 执行 JSON 解析与序列化
const BLOCKING_TRANSFORM_THRESHOLD: usize = 16 * 1024;

/// 优先走 Zero-DOM 流式字节补丁器直接切片拼接；仅在未覆盖操作（如 `Rename`）或输入不适时
/// 回退并按需复用前序插件（如 `RequestValidator`）已解析的 JSON DOM 执行转换。
fn transform_dom_or_bytes(
    patch_plan: Option<&StreamingPatchPlan>,
    cached_dom: Option<serde_json::Value>,
    raw: &[u8],
    operations: &[CompiledTransformOp],
) -> Option<Vec<u8>> {
    apply_patch_or_dom(
        "RequestTransform",
        patch_plan,
        cached_dom,
        raw,
        operations,
        false,
    )
    .ok()
}

/// 请求体转换插件：对下游 JSON 请求体执行字段级的增删改与重命名。
pub struct RequestTransformPlugin {
    operations: Arc<Vec<CompiledTransformOp>>,
    patch_plan: Option<Arc<StreamingPatchPlan>>,
    max_body_size: usize,
    body_budget: BodyMemoryBudget,
    sm4_headers: Vec<super::transform_ops::CompiledSm4HeaderOp>,
}

impl RequestTransformPlugin {
    pub fn new(config: RequestTransformConfig) -> anyhow::Result<Self> {
        Self::with_context(config, &PluginBuildContext::default())
    }

    pub fn with_context(
        config: RequestTransformConfig,
        context: &PluginBuildContext,
    ) -> anyhow::Result<Self> {
        validate_config_fields(&config)?;

        let compiled = try_compile_transforms(&config.operations)?;
        let patch_plan = StreamingPatchPlan::compile(&compiled).map(Arc::new);
        let sm4_headers = super::transform_ops::compile_sm4_header_ops(&config.sm4_headers)?;
        Ok(Self {
            operations: Arc::new(compiled),
            patch_plan,
            max_body_size: config.max_body_size,
            body_budget: context.body_budget(),
            sm4_headers,
        })
    }
}

impl GatewayPlugin for RequestTransformPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        if !self.sm4_headers.is_empty() {
            let updates = match super::transform_ops::compute_sm4_header_updates(
                &session.req_header().headers,
                &self.sm4_headers,
            ) {
                Ok(u) => u,
                Err(err) => {
                    log::warn!("RequestTransform SM4 Header 处理失败: {err}");
                    return HookOutput::Ready(Ok(PluginAction::reject(
                        400,
                        "Bad Request",
                        "请求头 SM4 加解密校验失败",
                    )));
                }
            };
            let req = session.req_header_mut();
            for (name, val) in updates {
                let _ = req.insert_header(name, val);
            }
        }
        HookOutput::Ready(Ok(
            match prepare_json_body_pipeline(
                session,
                ctx,
                JsonBodyPreflightOptions {
                    max_body_size: self.max_body_size,
                    skip_non_identity_encoding: true,
                    strip_content_length: true,
                },
            ) {
                Ok(true) => {
                    ctx.set_state(RequestTransformState);
                    PluginAction::Continue
                }
                Ok(false) => PluginAction::Continue,
                Err(reject) => reject,
            },
        ))
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        if !ctx.has_state::<RequestTransformState>() {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        }
        let full_bytes = match drive_shared_body_chunk(
            "RequestTransform",
            self.max_body_size,
            &self.body_budget,
            ctx,
            body,
            end_of_stream,
        ) {
            SharedBodyChunkOutcome::Buffering | SharedBodyChunkOutcome::Empty => {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            }
            SharedBodyChunkOutcome::ShortCircuit(action) => {
                return HookOutput::Ready(Ok(action));
            }
            SharedBodyChunkOutcome::Ready(bytes) => bytes,
        };

        let cached_dom = take_cached_request_json_if_matches(ctx, &full_bytes);
        let orig_len = full_bytes.len();
        let offload = orig_len > BLOCKING_TRANSFORM_THRESHOLD;
        let ops = self.operations.clone();
        let patch_plan = self.patch_plan.clone();
        super::body_pipeline::run_with_offload(
            "RequestTransform",
            "等待请求体转换任务",
            offload,
            move || {
                let transformed =
                    transform_dom_or_bytes(patch_plan.as_deref(), cached_dom, &full_bytes, &ops);
                (full_bytes, transformed)
            },
            move |(full_bytes, transformed)| {
                match transformed {
                    Some(new_bytes) => {
                        log::debug!(
                            "RequestTransform: 成功完成请求体转换, 原大小: {} 字节 -> 新大小: {} 字节",
                            orig_len,
                            new_bytes.len()
                        );
                        *body = Some(Bytes::from(new_bytes));
                    }
                    None => {
                        *body = Some(full_bytes);
                    }
                }
                PluginAction::Continue
            },
        )
    }
}

impl GatewayPluginWithConfig for RequestTransformPlugin {
    type Config = RequestTransformConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Self::create_with_config_and_context(config, &PluginBuildContext::default())
    }

    fn create_with_config_and_context(
        config: Self::Config,
        context: &PluginBuildContext,
    ) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::with_context(config, context).map_err(
            |error| crate::PluginError::construction(META.name, error),
        )?))
    }
}

crate::register_plugin!(
    RequestTransformPlugin,
    galax_plugin_schema::request_transform::META
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PluginState, RequestCoreView};
    use crate::impls::transform_ops::{TransformOp, apply_compiled_transforms};

    #[test]
    fn test_request_transform_config_deserialization() {
        let json = serde_json::json!({
            "operations": [
                {
                    "action": "set",
                    "path": "$.metadata.gateway",
                    "value": "Galax"
                },
                {
                    "action": "remove",
                    "path": "$.internal_debug"
                },
                {
                    "action": "rename",
                    "from": "userName",
                    "to": "username"
                }
            ],
            "max_body_size": 1048576
        });
        let config: RequestTransformConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.operations.len(), 3);
        assert_eq!(config.max_body_size, 1048576);

        let plugin = RequestTransformPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[tokio::test]
    async fn test_request_transform_streaming_and_exceeded() {
        let config = RequestTransformConfig {
            operations: vec![TransformOp::Set {
                path: "$.tag".to_string(),
                value: serde_json::Value::String("v1".to_string()),
            }],
            max_body_size: 20,
            sm4_headers: Vec::new(),
        };
        let plugin = RequestTransformPlugin::new(config).unwrap();

        let mut session = crate::impls::test_support::mock_empty_session();
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        ctx.set_state(RequestTransformState);

        // 块 1: 扣留为占位空 Bytes
        let mut chunk1 = Some(Bytes::from_static(b"{\"a\":"));
        let act1 = plugin
            .request_body_filter(&mut session, &mut chunk1, false, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(act1, PluginAction::Continue);
        assert!(chunk1.as_ref().is_some_and(Bytes::is_empty));

        // 块 2: 结束，转换并写回
        let mut chunk2 = Some(Bytes::from_static(b"1}"));
        let act2 = plugin
            .request_body_filter(&mut session, &mut chunk2, true, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(act2, PluginAction::Continue);
        let transformed = chunk2.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&transformed).unwrap();
        assert_eq!(parsed["tag"], "v1");
        assert_eq!(parsed["a"], 1);

        // 超限测试
        let small_plugin = RequestTransformPlugin::new(RequestTransformConfig {
            operations: vec![TransformOp::Set {
                path: "$.tag".to_string(),
                value: serde_json::Value::String("v1".to_string()),
            }],
            max_body_size: 10,
            sm4_headers: Vec::new(),
        })
        .unwrap();
        let mut ctx_overflow_state = PluginState::with_active_slot(0);
        let mut ctx_overflow = PluginCtx::new(RequestCoreView::default(), &mut ctx_overflow_state);
        ctx_overflow.set_state(RequestTransformState);
        let mut big = Some(Bytes::from_static(b"123456789012345"));
        let act_overflow = small_plugin
            .request_body_filter(&mut session, &mut big, false, &mut ctx_overflow)
            .resolve()
            .await
            .unwrap();
        match act_overflow {
            PluginAction::ShortCircuit { status, .. } => assert_eq!(status, 413),
            _ => panic!("超限应当返回 413"),
        }
    }

    #[test]
    fn test_streaming_patch_plan_matches_dom_equivalence_and_fallbacks() {
        let ops = vec![
            TransformOp::Set {
                path: "user.gateway".to_string(),
                value: serde_json::json!("galax"),
            },
            TransformOp::Set {
                path: "$.metadata.version".to_string(),
                value: serde_json::json!(2),
            },
            TransformOp::Set {
                path: "user.role".to_string(),
                value: serde_json::json!("super"),
            },
            TransformOp::Remove {
                path: "secret".to_string(),
            },
            TransformOp::Remove {
                path: "nested.drop".to_string(),
            },
        ];
        let compiled = try_compile_transforms(&ops).unwrap();
        let plan = StreamingPatchPlan::compile(&compiled).expect("应构造零 DOM 补丁计划");

        let payloads: &[&[u8]] = &[
            br#"{"secret":true,"user":{"name":"alice","role":"guest"},"items":{"k0":"{a}[b]\"c","k1":[1,2,3]},"nested":{"drop":"x","keep":1}}"#,
            br#"{"user":"scalar_will_be_replaced"}"#,
            br#"{}"#,
            br#"{"a\"b": 1, "secret": "bye"}"#,
        ];

        for raw in payloads {
            let mut dom_expected: serde_json::Value = serde_json::from_slice(raw).unwrap();
            apply_compiled_transforms(&mut dom_expected, &compiled);

            let patched = plan.try_apply(raw).expect("流式补丁应成功应用");
            let dom_actual: serde_json::Value =
                serde_json::from_slice(&patched).expect("流式补丁输出必须是合法 JSON");
            assert_eq!(
                dom_actual,
                dom_expected,
                "流式补丁输出必须与 DOM 转换 100% 等价: {}",
                String::from_utf8_lossy(&patched)
            );
        }

        // 错误或不支持情况必须安全返回 None 并通过回退保障等价
        assert!(plan.try_apply(br#"[1,2,3]"#).is_none());
        assert!(plan.try_apply(br#"{"secret":1,}"#).is_none());
        assert!(
            plan.try_apply(br#"{"user":{"name":"a"},"user":{"name":"b"}}"#)
                .is_none()
        );

        let rename_compiled = try_compile_transforms(&[TransformOp::Rename {
            from: "a".to_string(),
            to: "b".to_string(),
        }])
        .unwrap();
        assert!(StreamingPatchPlan::compile(&rename_compiled).is_none());
    }
}
