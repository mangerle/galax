use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::PluginCtx;
use crate::runtime::{BodyBudgetCell, PluginBuildContext};
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginError, PluginPhases,
};
use bytes::Bytes;
use jsonschema::Validator;
use pingora::proxy::Session;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

fn default_400() -> u16 {
    400
}

fn default_true() -> bool {
    true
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
    #[serde(default = "default_true")]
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
    /// 纯内存执行 JSON 解析与单次 Schema 校验，消除错误分支重复校验两遍的开销。
    fn validate_json_payload(
        validator: &Validator,
        full_bytes: &[u8],
        reject_status: u16,
        verbose_error: bool,
    ) -> Option<PluginAction> {
        let json_value: serde_json::Value = match serde_json::from_slice(full_bytes) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("RequestValidator: 请求体不是合法的 JSON: {:?}", e);
                return Some(PluginAction::reject(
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
                    path: err.instance_path.to_string(),
                    message: err.to_string(),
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
                return Some(PluginAction::ShortCircuit {
                    status: reject_status,
                    body: Bytes::from(body_str),
                    headers: None,
                    reason: Some("JSON Schema 规范校验未通过".to_string()),
                });
            }
        } else if !validator.is_valid(&json_value) {
            log::warn!("RequestValidator: 请求体 JSON Schema 校验失败");
            return Some(PluginAction::reject(
                reject_status,
                "SCHEMA_VALIDATION_FAILED",
                "请求体未能通过 JSON Schema 规范校验",
            ));
        }

        None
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
        jsonschema::validator_for(&config.schema)
            .map_err(|e| anyhow::anyhow!("编译 JSON Schema 失败: {:?}", e))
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
    fn name(&self) -> &str {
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
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let req_header = session.req_header();

            // 1. GET / HEAD / DELETE 等无 body 方法直接放行
            if matches!(
                req_header.method,
                http::Method::GET
                    | http::Method::HEAD
                    | http::Method::DELETE
                    | http::Method::OPTIONS
                    | http::Method::TRACE
            ) {
                return Ok(PluginAction::Continue);
            }

            // 2. 检查 Content-Type：非 JSON 请求跳过校验直接放行
            let content_type = req_header
                .headers
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();

            let is_json = content_type.starts_with("application/json")
                || content_type.starts_with("application/problem+json")
                || content_type.contains("+json");

            if !is_json {
                return Ok(PluginAction::Continue);
            }

            // 3. 检查 Content-Length：若已知超限则直接 413 拦截早停
            if let Some(content_length) = req_header
                .headers
                .get(http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<usize>().ok())
            {
                if content_length > self.max_body_size {
                    log::warn!(
                        "RequestValidator: 请求体大小 [{}] 超出 max_body_size [{}] 字节限制",
                        content_length,
                        self.max_body_size
                    );
                    return Ok(PluginAction::reject(
                        413,
                        "Payload Too Large",
                        &format!("请求体大小超出限制，最大允许 {} 字节", self.max_body_size),
                    ));
                }
            }

            // 初始化缓冲收集器
            let state = ValidatorState {
                collector: BodyBufferCollector::with_budget(
                    self.max_body_size,
                    self.body_budget.get(),
                ),
            };
            ctx.set_state(state);

            Ok(PluginAction::Continue)
        })())
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let Some(state) = ctx.get_state_mut::<ValidatorState>() else {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        };

        match state.collector.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => {
                // 中间块扣留，*body 已置为 None，避免提前泄漏给上游
                HookOutput::Ready(Ok(PluginAction::Continue))
            }
            BufferResult::BudgetExhausted => {
                log::warn!("RequestValidator: 全局 Body 缓冲内存配额耗尽，返回 503");
                HookOutput::Ready(Ok(PluginAction::reject(
                    503,
                    "Service Unavailable",
                    "全局 Body 缓冲内存配额耗尽，请稍后重试",
                )))
            }
            BufferResult::Exceeded { current_len, limit } => {
                log::warn!(
                    "RequestValidator: 请求体累计大小 [{}] 超出上限 [{}], 触发拦截",
                    current_len,
                    limit
                );
                HookOutput::Ready(Ok(PluginAction::reject(
                    413,
                    "Payload Too Large",
                    &format!("请求体大小超出限制，最大允许 {} 字节", limit),
                )))
            }
            BufferResult::Completed(full_bytes) => {
                if full_bytes.is_empty() {
                    return HookOutput::Ready(Ok(PluginAction::Continue));
                }

                if full_bytes.len() > VALIDATE_OFFLOAD_THRESHOLD {
                    let validator = Arc::clone(&self.validator);
                    let reject_status = self.reject_status;
                    let verbose_error = self.verbose_error;
                    return HookOutput::Pending(Box::pin(async move {
                        let bytes_for_task = full_bytes.clone();
                        let rejection = tokio::task::spawn_blocking(move || {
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

                        if let Some(action) = rejection {
                            return Ok(action);
                        }
                        *body = Some(full_bytes);
                        Ok(PluginAction::Continue)
                    }));
                }

                if let Some(action) = Self::validate_json_payload(
                    &self.validator,
                    &full_bytes,
                    self.reject_status,
                    self.verbose_error,
                ) {
                    return HookOutput::Ready(Ok(action));
                }

                // 校验通过：一次性注入完整的请求体发往上游后端
                *body = Some(full_bytes);
                HookOutput::Ready(Ok(PluginAction::Continue))
            }
        }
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

        let (_client, server) = tokio::io::duplex(1024);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);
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

        // 块 2 (结束块): 校验通过，整包注入 *body
        let mut chunk2 = Some(Bytes::from_static(b"\"bob\"}"));
        let action2 = plugin
            .request_body_filter(&mut session, &mut chunk2, true, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(action2, PluginAction::Continue);
        assert_eq!(
            chunk2.unwrap().as_ref(),
            b"{\"name\":\"bob\"}",
            "校验通过后必须一次性注入完整请求体"
        );
    }
}
