use super::validator_selective::SelectiveSchemaPlan;
use crate::context::PluginCtx;
use crate::impls::body_pipeline::{
    JsonBodyPreflightOptions, SharedBodyChunkOutcome, drive_shared_body_chunk,
    prepare_json_body_pipeline, set_cached_request_json,
};
use crate::runtime::{BodyMemoryBudget, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
};
use bytes::Bytes;
use jsonschema::Validator;
use pingora::proxy::Session;
use serde::Serialize;
use std::borrow::Cow;
use std::sync::Arc;

pub use galax_plugin_schema::request_validator::*;

/// 超过此阈值 (64 KiB) 的 JSON 请求体卸载到阻塞线程池执行反序列化与 Schema 校验，
/// 既避免常规 API 请求频繁切换阻塞池，又防止超大 payload 占用事件循环工作线程。
const VALIDATE_OFFLOAD_THRESHOLD: usize = 64 * 1024;

/// 暂存在插件槽位状态中的请求体校验激活标记（零大小零堆分配）
pub(crate) struct ValidatorState;

/// 详细校验错误详情条目
#[derive(Debug, Serialize)]
struct SchemaErrorItem {
    path: String,
    message: String,
}

/// 请求体 JSON Schema 校验插件：在网关层将不符合规范的请求阻断在最外层。
pub struct RequestValidatorPlugin {
    validator: Arc<Validator>,
    selective_plan: Option<Arc<SelectiveSchemaPlan>>,
    reject_status: u16,
    verbose_error: bool,
    max_body_size: usize,
    body_budget: BodyMemoryBudget,
}

impl RequestValidatorPlugin {
    /// 纯内存执行 JSON 解析与单次 Schema 校验；若解析产生完整 DOM 则返回 `Some(dom)` 供后续缓存复用，
    /// 若经静态裁剪跳过了无约束子树则返回 `None` 防止残缺 DOM 污染下游缓存。
    fn validate_json_payload(
        validator: &Validator,
        selective_plan: Option<&SelectiveSchemaPlan>,
        full_bytes: &[u8],
        reject_status: u16,
        verbose_error: bool,
    ) -> Result<Option<serde_json::Value>, PluginAction> {
        let (json_value, is_complete_dom) = match selective_plan {
            Some(plan) => match plan.parse_selective(full_bytes) {
                Ok(pair) => pair,
                Err(e) => {
                    log::warn!("RequestValidator: 请求体不是合法的 JSON: {:?}", e);
                    return Err(PluginAction::reject(
                        reject_status,
                        "INVALID_JSON",
                        "请求体不是合法的 JSON 格式",
                    ));
                }
            },
            None => match serde_json::from_slice::<serde_json::Value>(full_bytes) {
                Ok(v) => (v, true),
                Err(e) => {
                    log::warn!("RequestValidator: 请求体不是合法的 JSON: {:?}", e);
                    return Err(PluginAction::reject(
                        reject_status,
                        "INVALID_JSON",
                        "请求体不是合法的 JSON 格式",
                    ));
                }
            },
        };

        if verbose_error {
            let mut errors = Vec::new();
            for err in validator.iter_errors(&json_value) {
                errors.push(SchemaErrorItem {
                    path: err.instance_path().to_string(),
                    // 遮蔽请求体原始字段值，防止密码、密钥等敏感输入通过校验错误详情响应回显泄漏
                    message: err.masked().to_string(),
                });
            }
            if !errors.is_empty() {
                log::warn!("RequestValidator: 请求体 JSON Schema 校验失败");
                #[derive(Serialize)]
                struct VerboseRejectResponse {
                    error: &'static str,
                    message: &'static str,
                    details: Vec<SchemaErrorItem>,
                }
                let resp = VerboseRejectResponse {
                    error: "SCHEMA_VALIDATION_FAILED",
                    message: "请求体未能通过 JSON Schema 规范校验",
                    details: errors,
                };
                let body_str = serde_json::to_string(&resp).unwrap_or_else(|_| {
                    r#"{"error":"SCHEMA_VALIDATION_FAILED","message":"Schema validation failed"}"#
                        .to_string()
                });
                return Err(PluginAction::ShortCircuit {
                    status: reject_status,
                    body: Bytes::from(body_str),
                    headers: None,
                    reason: Some(Cow::Borrowed("JSON Schema 规范校验未通过")),
                });
            }
        } else if !validator.is_valid(&json_value) {
            log::warn!("RequestValidator: 请求体 JSON Schema 校验失败");
            return Err(PluginAction::reject(
                reject_status,
                "SCHEMA_VALIDATION_FAILED",
                "请求体未能通过 JSON Schema 规范校验",
            ));
        }

        Ok(is_complete_dom.then_some(json_value))
    }

    pub fn new(config: RequestValidatorConfig) -> anyhow::Result<Self> {
        Self::with_context(config, &PluginBuildContext::default())
    }

    pub fn with_context(
        config: RequestValidatorConfig,
        context: &PluginBuildContext,
    ) -> anyhow::Result<Self> {
        // 单次完成字段校验、恒假静态检测与 Validator 编译，消除原本 2~3 次重复编译。
        let validator =
            galax_plugin_schema::request_validator::validate_and_compile_validator(&config)?;
        let selective_plan = SelectiveSchemaPlan::compile(&config.schema).map(Arc::new);

        Ok(Self {
            validator: Arc::new(validator),
            selective_plan,
            reject_status: config.reject_status,
            verbose_error: config.verbose_error,
            max_body_size: config.max_body_size,
            body_budget: context.body_budget(),
        })
    }
}
impl GatewayPlugin for RequestValidatorPlugin {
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
        HookOutput::Ready(Ok(
            match prepare_json_body_pipeline(
                session,
                ctx,
                JsonBodyPreflightOptions {
                    max_body_size: self.max_body_size,
                    skip_non_identity_encoding: false,
                    strip_content_length: false,
                },
            ) {
                Ok(true) => {
                    ctx.set_state(ValidatorState);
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
        if !ctx.has_state::<ValidatorState>() {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        }
        let full_bytes = match drive_shared_body_chunk(
            "RequestValidator",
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

        let offload = full_bytes.len() > VALIDATE_OFFLOAD_THRESHOLD;
        if !offload {
            // 小请求体同步校验直接借用插件字段，避免为每个请求克隆 Arc 与构造闭包。
            let validation = Self::validate_json_payload(
                &self.validator,
                self.selective_plan.as_deref(),
                &full_bytes,
                self.reject_status,
                self.verbose_error,
            );
            return HookOutput::Ready(Ok(apply_validation_outcome(
                ctx, body, full_bytes, validation,
            )));
        }
        let validator = Arc::clone(&self.validator);
        let selective_plan = self.selective_plan.clone();
        let reject_status = self.reject_status;
        let verbose_error = self.verbose_error;
        super::body_pipeline::run_with_offload(
            "RequestValidator",
            "等待请求体校验任务",
            true,
            move || {
                let validation = Self::validate_json_payload(
                    &validator,
                    selective_plan.as_deref(),
                    &full_bytes,
                    reject_status,
                    verbose_error,
                );
                (full_bytes, validation)
            },
            move |(full_bytes, validation)| {
                apply_validation_outcome(ctx, body, full_bytes, validation)
            },
        )
    }
}

/// 统一处理同步与异步校验完成后的 DOM 缓存回写及请求体注入。
fn apply_validation_outcome(
    ctx: &mut PluginCtx,
    body: &mut Option<Bytes>,
    full_bytes: Bytes,
    validation: Result<Option<serde_json::Value>, PluginAction>,
) -> PluginAction {
    match validation {
        Err(action) => action,
        Ok(parsed_dom) => {
            if let Some(dom) = parsed_dom {
                set_cached_request_json(ctx, full_bytes.clone(), dom);
            }
            // 校验通过：一次性注入完整的请求体发往上游后端
            *body = Some(full_bytes);
            PluginAction::Continue
        }
    }
}

impl GatewayPluginWithConfig for RequestValidatorPlugin {
    type Config = RequestValidatorConfig;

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
    RequestValidatorPlugin,
    galax_plugin_schema::request_validator::META
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PluginState, RequestCoreView};

    #[test]
    fn test_request_validator_config_deserialization() {
        let json = serde_json::json!({
            "schema": {
                "type": "object",
                "required": ["name", "age"],
                "properties": {
                    "name": { "type": "string" },
                    "age": { "type": "integer", "minimum": 0 }
                }
            },
            "reject_status": 422,
            "verbose_error": true,
            "max_body_size": 2048
        });
        let config: RequestValidatorConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.reject_status, 422);
        assert!(config.verbose_error);
        assert_eq!(config.max_body_size, 2048);

        let plugin = RequestValidatorPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_request_validator_invalid_schema() {
        let json = serde_json::json!({
            "schema": {
                "type": "invalid_unknown_type"
            }
        });
        let config: RequestValidatorConfig = serde_json::from_value(json).unwrap();
        let plugin = RequestValidatorPlugin::new(config);
        assert!(plugin.is_err());
    }

    #[test]
    fn test_request_validator_validate_logic() {
        let json = serde_json::json!({
            "schema": {
                "type": "object",
                "required": ["user_id"],
                "properties": {
                    "user_id": { "type": "string", "minLength": 3 }
                }
            }
        });
        let config: RequestValidatorConfig = serde_json::from_value(json).unwrap();
        let plugin = RequestValidatorPlugin::new(config).unwrap();

        // 合法请求体
        let valid_data = serde_json::json!({ "user_id": "alice" });
        assert!(plugin.validator.validate(&valid_data).is_ok());

        // 不合法请求体（缺少必填项）
        let invalid_data = serde_json::json!({ "other": 123 });
        assert!(plugin.validator.validate(&invalid_data).is_err());

        // 不合法请求体（长度不满足）
        let short_data = serde_json::json!({ "user_id": "a" });
        assert!(plugin.validator.validate(&short_data).is_err());
    }

    #[tokio::test]
    async fn test_request_validator_streaming_body_filter() {
        let json = serde_json::json!({
            "schema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "name": { "type": "string" }
                }
            }
        });
        let config: RequestValidatorConfig = serde_json::from_value(json).unwrap();
        let plugin = RequestValidatorPlugin::new(config).unwrap();

        let mut session = crate::impls::test_support::mock_empty_session();
        let mut ctx_state = PluginState::with_active_slot(0);
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
        ctx.set_state(ValidatorState);

        // 块 1 (中间块): 必须被扣留，*body 置为空 Bytes 占位以维持 Pingora 流未结束语义
        let mut chunk1 = Some(Bytes::from_static(b"{\"name\":"));
        let action1 = plugin
            .request_body_filter(&mut session, &mut chunk1, false, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(action1, PluginAction::Continue);
        assert!(
            chunk1.as_ref().is_some_and(Bytes::is_empty),
            "中间块必须置为空 Bytes 占位"
        );

        let mut chunk2_bytes = Some(Bytes::from_static(b"\"bob\"}"));
        let action2 = plugin
            .request_body_filter(&mut session, &mut chunk2_bytes, true, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(action2, PluginAction::Continue);
        let validated = chunk2_bytes.unwrap();
        assert_eq!(
            validated.as_ref(),
            b"{\"name\":\"bob\"}",
            "校验通过后必须一次性注入完整请求体"
        );
        // 共享 JSON DOM 缓存生效，后续转换插件可直接零重解析复用
        let cached =
            crate::impls::body_pipeline::take_cached_request_json_if_matches(&mut ctx, &validated);
        assert_eq!(
            cached
                .as_ref()
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str()),
            Some("bob")
        );
    }

    #[test]
    fn test_request_validator_verbose_error_masks_sensitive_value() {
        let json = serde_json::json!({
            "schema": {
                "type": "object",
                "required": ["secret"],
                "properties": {
                    "secret": { "type": "string", "minLength": 16 }
                }
            },
            "verbose_error": true
        });
        let config: RequestValidatorConfig = serde_json::from_value(json).unwrap();
        let plugin = RequestValidatorPlugin::new(config).unwrap();

        let payload = br#"{"secret":"my-raw-secret-1"}"#;
        let action = RequestValidatorPlugin::validate_json_payload(
            &plugin.validator,
            plugin.selective_plan.as_deref(),
            payload,
            plugin.reject_status,
            plugin.verbose_error,
        );

        let Err(PluginAction::ShortCircuit { status, body, .. }) = action else {
            panic!("应当返回 ShortCircuit 拦截动作");
        };
        assert_eq!(status, 400);
        let body_text = std::str::from_utf8(&body).unwrap();
        assert!(
            !body_text.contains("my-raw-secret-1"),
            "详细校验错误响应中不得泄漏原始请求字段值: {body_text}"
        );
        assert!(
            body_text.contains("/secret"),
            "响应中应保留错误定位路径: {body_text}"
        );
    }

    #[tokio::test]
    async fn test_request_validator_enforces_body_for_delete_and_forged_content_type() {
        let config: RequestValidatorConfig = serde_json::from_value(serde_json::json!({
            "schema": {
                "type": "object",
                "required": ["name"]
            }
        }))
        .unwrap();
        let plugin = RequestValidatorPlugin::new(config).unwrap();
        let body = b"{\"other\":123}";

        for request in [
            format!(
                "POST /api HTTP/1.1\r\nHost: example.com\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
                body.len()
            ),
            format!(
                "DELETE /api HTTP/1.1\r\nHost: example.com\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            ),
        ] {
            let mut session = crate::impls::test_support::mock_session(request.as_bytes()).await;
            let mut ctx_state = PluginState::with_active_slot(0);
            let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
            let action = plugin
                .request_filter(&mut session, &mut ctx)
                .resolve()
                .await
                .expect("请求预检不应异常");
            assert_eq!(action, PluginAction::Continue);
            assert!(
                ctx.has_state::<ValidatorState>(),
                "请求体校验必须激活，不因 DELETE 或伪造 Content-Type 跳过"
            );

            let mut body_chunk = Some(Bytes::from_static(body));
            let action = plugin
                .request_body_filter(&mut session, &mut body_chunk, true, &mut ctx)
                .resolve()
                .await
                .expect("请求体校验不应异常");
            assert!(
                matches!(action, PluginAction::ShortCircuit { status: 400, .. }),
                "非法请求体必须被 Schema 校验拦截"
            );
        }
    }

    #[test]
    fn test_request_validator_rejects_unsatisfiable_schema() {
        let json = serde_json::json!({
            "schema": {
                "type": "object",
                "required": ["count"],
                "properties": {
                    "count": { "type": "integer", "minimum": 10, "maximum": 5 }
                }
            }
        });
        let config: RequestValidatorConfig = serde_json::from_value(json).unwrap();
        assert!(
            galax_plugin_schema::request_validator::validate_config_fields(&config).is_err(),
            "配置校验应拒绝恒假 Schema"
        );
        assert!(
            RequestValidatorPlugin::new(config).is_err(),
            "插件构造应拒绝恒假 Schema"
        );
    }

    #[tokio::test]
    async fn test_selective_validator_equivalency_and_syntax_enforcement() {
        let plugin = RequestValidatorPlugin::new(RequestValidatorConfig {
            schema: serde_json::json!({
                "type": "object",
                "required": ["user", "items"],
                "properties": {
                    "user": { "type": "object", "required": ["name"] }
                }
            }),
            reject_status: 400,
            verbose_error: true,
            max_body_size: 8192,
        })
        .unwrap();
        assert!(plugin.selective_plan.is_some(), "应激活选择性裁剪校验计划");

        // 1. 合法带大量未声明子字段与尾部非法字节检测
        let valid = br#"{"user":{"name":"alice"},"items":{"k0":"v0","k1":[1,2,3]},"extra":true}"#;
        assert!(
            matches!(
                RequestValidatorPlugin::validate_json_payload(
                    &plugin.validator,
                    plugin.selective_plan.as_deref(),
                    valid,
                    400,
                    true,
                ),
                Ok(None)
            ),
            "跳过无关子树后应校验通过且不向缓存注入残缺 DOM"
        );

        // 2. 仅出现于 required 中的字段含语法错误或尾部垃圾，必须严格拒绝为 INVALID_JSON
        for bad in [
            br#"{"user":{"name":"alice"},"items":{"k0":bad_token}}"#.as_slice(),
            br#"{"user":{"name":"alice"},"items":{}} trailing"#.as_slice(),
        ] {
            let res = RequestValidatorPlugin::validate_json_payload(
                &plugin.validator,
                plugin.selective_plan.as_deref(),
                bad,
                400,
                true,
            );
            assert!(res.is_err(), "损坏的 JSON 必须被 IgnoredAny 严格拒绝");
        }

        // 3. 缺失必填字段或非对象类型必须按 Schema 规则精确拒绝
        assert!(
            RequestValidatorPlugin::validate_json_payload(
                &plugin.validator,
                plugin.selective_plan.as_deref(),
                br#"{"user":{"name":"alice"}}"#,
                400,
                true,
            )
            .is_err()
        );
        assert!(
            RequestValidatorPlugin::validate_json_payload(
                &plugin.validator,
                plugin.selective_plan.as_deref(),
                br#"[1,2,3]"#,
                400,
                true,
            )
            .is_err()
        );

        // 4. additionalProperties: false 必须安全回退全量解析而不裁剪
        let strict_plugin = RequestValidatorPlugin::new(RequestValidatorConfig {
            schema: serde_json::json!({
                "type": "object",
                "required": ["name"],
                "additionalProperties": false,
                "properties": { "name": { "type": "string" } }
            }),
            reject_status: 400,
            verbose_error: false,
            max_body_size: 4096,
        })
        .unwrap();
        assert!(strict_plugin.selective_plan.is_none());
    }
}
