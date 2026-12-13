use crate::body_collector::BodyBufferCollector;
use crate::context::PluginCtx;
use crate::impls::body_pipeline::{
    JsonBodyChunkOutcome, JsonBodyPreflightOptions, drive_json_body_chunk,
    prepare_json_body_collector,
};
use crate::runtime::{BodyBudgetCell, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginError, PluginPhases,
};
use bytes::Bytes;
use jsonschema::{Validator, canonical::Satisfiability, canonicalize};
use pingora::proxy::Session;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::Arc;

fn default_400() -> u16 {
    400
}

fn default_body_limit() -> usize {
    4 * 1024 * 1024 // 默认 4MB
}

/// 超过此阈值 (16KB) 的 JSON 请求体卸载到阻塞线程池执行反序列化与 Schema 校验，
/// 避免阻塞 Pingora Tokio 事件循环工作线程。
const VALIDATE_OFFLOAD_THRESHOLD: usize = 16 * 1024;

/// 请求体 JSON Schema 校验插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct RequestValidatorConfig {
    /// JSON Schema 定义（内联 JSON 对象）
    pub schema: serde_json::Value,
    /// 校验失败时的 HTTP 状态码，默认 400
    #[serde(default = "default_400")]
    pub reject_status: u16,
    /// 是否在响应体中返回详细的校验错误信息，默认 true
    #[serde(default = "crate::impls::default_true")]
    pub verbose_error: bool,
    /// 请求体最大处理大小（字节），超过则拒绝请求，默认 4MB
    #[serde(default = "default_body_limit")]
    pub max_body_size: usize,
}

/// 暂存在 PluginCtx 中的请求体校验状态
struct ValidatorState {
    collector: BodyBufferCollector,
}

/// 详细校验错误详情条目
#[derive(Debug, Serialize)]
struct SchemaErrorItem {
    path: String,
    message: String,
}

/// 请求体 JSON Schema 校验插件：在网关层将不符合规范的请求阻断在最外层。
pub struct RequestValidatorPlugin {
    validator: Arc<Validator>,
    reject_status: u16,
    verbose_error: bool,
    max_body_size: usize,
    body_budget: BodyBudgetCell,
}

impl RequestValidatorPlugin {
    /// 纯内存执行 JSON 解析与单次 Schema 校验，通过时返回已解析 DOM 供后续转换插件复用。
    fn validate_json_payload(
        validator: &Validator,
        full_bytes: &[u8],
        reject_status: u16,
        verbose_error: bool,
    ) -> Result<serde_json::Value, PluginAction> {
        let json_value: serde_json::Value = match serde_json::from_slice(full_bytes) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("RequestValidator: 请求体不是合法的 JSON: {:?}", e);
                return Err(PluginAction::reject(
                    reject_status,
                    "INVALID_JSON",
                    "请求体不是合法的 JSON 格式",
                ));
            }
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

        Ok(json_value)
    }

    /// 校验配置并编译 JSON Schema（供构建与控制台预检共用）。
    fn validate_and_compile_schema(config: &RequestValidatorConfig) -> anyhow::Result<Validator> {
        if !(200..=599).contains(&config.reject_status) {
            anyhow::bail!(
                "无效的 HTTP 拦截状态码: {}, 必须落在 [200, 599] 范围内",
                config.reject_status
            );
        }

        if config.max_body_size == 0 {
            anyhow::bail!("max_body_size 不能为 0");
        }

        // 构造期一次性编译 JSON Schema 为 Validator，运行时零编译开销
        let validator = jsonschema::validator_for(&config.schema)
            .map_err(|e| anyhow::anyhow!("编译 JSON Schema 失败: {:?}", e))?;

        // 利用规范化引擎在配置期静态检测恒假 Schema，防止矛盾规则导致所有请求被全量误拦截
        if let Ok(canonical) = canonicalize(&config.schema)
            && canonical.satisfiability() == Satisfiability::No
        {
            anyhow::bail!("JSON Schema 存在逻辑矛盾，任何请求体都无法满足该规则（恒假 Schema）");
        }

        Ok(validator)
    }

    pub fn new(config: RequestValidatorConfig) -> anyhow::Result<Self> {
        let validator = Self::validate_and_compile_schema(&config)?;

        Ok(Self {
            validator: Arc::new(validator),
            reject_status: config.reject_status,
            verbose_error: config.verbose_error,
            max_body_size: config.max_body_size,
            body_budget: BodyBudgetCell::default(),
        })
    }
}
impl GatewayPlugin for RequestValidatorPlugin {
    fn name(&self) -> &'static str {
        "RequestValidator"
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
            match prepare_json_body_collector(
                session,
                &self.body_budget,
                JsonBodyPreflightOptions {
                    plugin_name: "RequestValidator",
                    max_body_size: self.max_body_size,
                    skip_non_identity_encoding: false,
                    strip_content_length: false,
                },
            ) {
                Ok(Some(collector)) => {
                    ctx.set_state(ValidatorState { collector });
                    PluginAction::Continue
                }
                Ok(None) => PluginAction::Continue,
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
        let full_bytes = {
            let Some(state) = ctx.get_state_mut::<ValidatorState>() else {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            };
            match drive_json_body_chunk(
                "RequestValidator",
                &mut state.collector,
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
            }
        };

        if full_bytes.len() > VALIDATE_OFFLOAD_THRESHOLD {
            let validator = Arc::clone(&self.validator);
            let reject_status = self.reject_status;
            let verbose_error = self.verbose_error;
            return HookOutput::Pending(Box::pin(async move {
                let bytes_for_task = full_bytes.clone();
                let validation = tokio::task::spawn_blocking(move || {
                    Self::validate_json_payload(
                        &validator,
                        &bytes_for_task,
                        reject_status,
                        verbose_error,
                    )
                })
                .await
                .map_err(|error| {
                    PluginError::from_anyhow(
                        "RequestValidator",
                        "等待请求体校验任务",
                        anyhow::Error::new(error),
                    )
                })?;

                match validation {
                    Err(action) => return Ok(action),
                    Ok(parsed_dom) => {
                        ctx.set_cached_request_json(full_bytes.clone(), parsed_dom);
                    }
                }
                *body = Some(full_bytes);
                Ok(PluginAction::Continue)
            }));
        }

        match Self::validate_json_payload(
            &self.validator,
            &full_bytes,
            self.reject_status,
            self.verbose_error,
        ) {
            Err(action) => return HookOutput::Ready(Ok(action)),
            Ok(parsed_dom) => {
                ctx.set_cached_request_json(full_bytes.clone(), parsed_dom);
            }
        }

        // 校验通过：一次性注入完整的请求体发往上游后端
        *body = Some(full_bytes);
        HookOutput::Ready(Ok(PluginAction::Continue))
    }
}

impl GatewayPluginWithConfig for RequestValidatorPlugin {
    type Config = RequestValidatorConfig;

    fn validate_config(config: Self::Config) -> crate::PluginResult<()> {
        let _ = Self::validate_and_compile_schema(&config)?;
        Ok(())
    }

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(
    RequestValidatorPlugin,
    "RequestValidator",
    "请求体 Schema 校验 (RequestValidator)",
    "根据配置的 JSON Schema 严格校验下游请求体，拦截非法数据并返回详细的错误路径与信息。",
    "security"
);

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut ctx = PluginCtx::default();
        ctx.set_state(ValidatorState {
            collector: BodyBufferCollector::new(1024),
        });

        // 块 1 (中间块): 必须被扣留，*body 置为 None
        let mut chunk1 = Some(Bytes::from_static(b"{\"name\":"));
        let action1 = plugin
            .request_body_filter(&mut session, &mut chunk1, false, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(action1, PluginAction::Continue);
        assert!(chunk1.is_none(), "中间块必须被扣留置 None");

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
        let cached = ctx.take_cached_request_json_if_matches(&validated);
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
            RequestValidatorPlugin::validate_config(config.clone()).is_err(),
            "配置校验应拒绝恒假 Schema"
        );
        assert!(
            RequestValidatorPlugin::new(config).is_err(),
            "插件构造应拒绝恒假 Schema"
        );
    }
}
