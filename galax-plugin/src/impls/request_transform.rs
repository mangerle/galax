use super::transform_ops::{
    CompiledTransformOp, TransformOp, apply_compiled_transforms, compile_transforms,
};
use super::transform_patch::StreamingPatchPlan;
use crate::context::PluginCtx;
use crate::impls::body_pipeline::{
    JsonBodyChunkOutcome, JsonBodyPreflightOptions, drive_shared_json_body_chunk,
    prepare_json_body_pipeline,
};
use crate::runtime::{BodyBudgetCell, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use bytes::Bytes;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;

fn default_2mb() -> usize {
    2 * 1024 * 1024 // 默认 2MB
}

/// 请求体转换插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct RequestTransformConfig {
    /// 字段操作列表，按顺序执行
    pub operations: Vec<TransformOp>,
    /// 请求体最大处理大小（字节），超过则拒绝请求，默认 2MB
    #[serde(default = "default_2mb")]
    pub max_body_size: usize,
}

/// 暂存在 GatewayCtx 中的转换激活标记（零堆分配内联存储）
struct RequestTransformState;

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
    if let Some(plan) = patch_plan
        && let Some(patched) = plan.try_apply(raw)
    {
        return Some(patched);
    }
    let mut root = match cached_dom {
        Some(dom) => dom,
        None => match serde_json::from_slice::<serde_json::Value>(raw) {
            Ok(v) => v,
            Err(e) => {
                log::warn!(
                    "RequestTransform: 解析请求体 JSON 失败, 跳过转换透传: {:?}",
                    e
                );
                return None;
            }
        },
    };
    apply_compiled_transforms(&mut root, operations);
    match serde_json::to_vec(&root) {
        Ok(new_bytes) => Some(new_bytes),
        Err(e) => {
            log::warn!("RequestTransform: 重新序列化 JSON 失败: {:?}", e);
            None
        }
    }
}

/// 请求体转换插件：对下游 JSON 请求体执行字段级的增删改与重命名。
pub struct RequestTransformPlugin {
    operations: Arc<Vec<CompiledTransformOp>>,
    patch_plan: Option<Arc<StreamingPatchPlan>>,
    max_body_size: usize,
    body_budget: BodyBudgetCell,
}

impl RequestTransformPlugin {
    /// 校验 RequestTransform 配置字段合法性（无副作用）。
    fn validate_config_fields(config: &RequestTransformConfig) -> anyhow::Result<()> {
        if config.max_body_size == 0 {
            anyhow::bail!("max_body_size 不能为 0");
        }
        Ok(())
    }

    pub fn new(config: RequestTransformConfig) -> anyhow::Result<Self> {
        Self::validate_config_fields(&config)?;

        let compiled = compile_transforms(&config.operations);
        let patch_plan = StreamingPatchPlan::compile(&compiled).map(Arc::new);
        Ok(Self {
            operations: Arc::new(compiled),
            patch_plan,
            max_body_size: config.max_body_size,
            body_budget: BodyBudgetCell::default(),
        })
    }
}

impl GatewayPlugin for RequestTransformPlugin {
    fn name(&self) -> &'static str {
        "RequestTransform"
    }

    fn attach_build_context(&self, context: &PluginBuildContext) {
        self.body_budget.set(context.body_budget());
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready(Ok(
            match prepare_json_body_pipeline(
                session,
                ctx,
                JsonBodyPreflightOptions {
                    plugin_name: "RequestTransform",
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
        let full_bytes = match drive_shared_json_body_chunk(
            "RequestTransform",
            self.max_body_size,
            &self.body_budget,
            ctx,
            body,
            end_of_stream,
        ) {
            JsonBodyChunkOutcome::Buffering | JsonBodyChunkOutcome::Empty => {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            }
            JsonBodyChunkOutcome::ShortCircuit(action) => {
                return HookOutput::Ready(Ok(action));
            }
            JsonBodyChunkOutcome::Ready(bytes) => bytes,
        };

        let cached_dom = ctx.take_cached_request_json_if_matches(&full_bytes);
        let orig_len = full_bytes.len();
        let ops = self.operations.clone();
        let patch_plan = self.patch_plan.clone();
        if orig_len > BLOCKING_TRANSFORM_THRESHOLD {
            return HookOutput::pending(async move {
                let bytes_clone = full_bytes.clone();
                let transformed = tokio::task::spawn_blocking(move || {
                    transform_dom_or_bytes(patch_plan.as_deref(), cached_dom, &bytes_clone, &ops)
                })
                .await
                .unwrap_or_else(|e| {
                    log::warn!("RequestTransform: spawn_blocking 任务异常: {:?}", e);
                    None
                });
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
                Ok(PluginAction::Continue)
            });
        }

        match transform_dom_or_bytes(patch_plan.as_deref(), cached_dom, &full_bytes, &ops) {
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
        HookOutput::Ready(Ok(PluginAction::Continue))
    }
}

impl GatewayPluginWithConfig for RequestTransformPlugin {
    type Config = RequestTransformConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        Self::validate_config_fields(&config).map_err(crate::PluginError::from)
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    RequestTransformPlugin,
    "RequestTransform",
    "请求体转换 (RequestTransform)",
    "对下游 JSON 请求体执行字段级的增删修改与重命名，实现接口协议适配与参数映射。",
    "traffic"
);

#[cfg(test)]
mod tests {
    use super::*;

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
        };
        let plugin = RequestTransformPlugin::new(config).unwrap();

        let mut session = crate::impls::test_support::mock_empty_session();
        let mut ctx = PluginCtx::default();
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
        })
        .unwrap();
        let mut ctx_overflow = PluginCtx::default();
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
        let compiled = compile_transforms(&ops);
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

        let rename_compiled = compile_transforms(&[TransformOp::Rename {
            from: "a".to_string(),
            to: "b".to_string(),
        }]);
        assert!(StreamingPatchPlan::compile(&rename_compiled).is_none());
    }
}
