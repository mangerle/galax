use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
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
    1024 * 1024 // 默认 1MB
}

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
    /// 请求体最大处理大小（字节），超过则跳过校验直接放行，默认 1MB
    #[serde(default = "default_body_limit")]
    pub max_body_size: usize,
}

/// 暂存在 GatewayCtx.protocol_state 中的请求体校验状态
struct ValidatorState {
    buffer: Vec<u8>,
    skipped: bool,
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
}

impl RequestValidatorPlugin {
    pub fn new(config: RequestValidatorConfig) -> anyhow::Result<Self> {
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

        Ok(Self {
            validator: Arc::new(validator),
            reject_status: config.reject_status,
            verbose_error: config.verbose_error,
            max_body_size: config.max_body_size,
        })
    }
}

#[async_trait]
impl GatewayPlugin for RequestValidatorPlugin {
    fn name(&self) -> &str {
        "RequestValidator"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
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

        // 3. 检查 Content-Length：若已知超限则跳过校验放行
        if let Some(content_length) = req_header
            .headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
        {
            if content_length > self.max_body_size {
                log::warn!(
                    "RequestValidator: 请求体大小 [{}] 超出 max_body_size [{}], 跳过 Schema 校验",
                    content_length,
                    self.max_body_size
                );
                return Ok(PluginAction::Continue);
            }
        }

        // 初始化缓冲状态
        let state = ValidatorState {
            buffer: Vec::new(),
            skipped: false,
        };
        ctx.protocol_state = Some(Box::new(state));

        Ok(PluginAction::Continue)
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state_any) = &mut ctx.protocol_state else {
            return Ok(PluginAction::Continue);
        };

        let Some(state) = state_any.downcast_mut::<ValidatorState>() else {
            return Ok(PluginAction::Continue);
        };

        if state.skipped {
            return Ok(PluginAction::Continue);
        }

        if let Some(chunk) = body {
            if state.buffer.len() + chunk.len() > self.max_body_size {
                log::warn!(
                    "RequestValidator: 请求体流式累计超过 max_body_size [{}], 跳过 Schema 校验",
                    self.max_body_size
                );
                state.skipped = true;
                state.buffer.clear();
                return Ok(PluginAction::Continue);
            }
            state.buffer.extend_from_slice(chunk);
        }

        if end_of_stream {
            if state.skipped {
                return Ok(PluginAction::Continue);
            }

            // 请求体为空且 end_of_stream
            if state.buffer.is_empty() {
                return Ok(PluginAction::Continue);
            }

            // 1. 反序列化 JSON
            let json_value: serde_json::Value = match serde_json::from_slice(&state.buffer) {
                Ok(v) => v,
                Err(e) => {
                    log::warn!("RequestValidator: 请求体不是合法的 JSON: {:?}", e);
                    return Ok(PluginAction::reject(
                        self.reject_status,
                        "INVALID_JSON",
                        "请求体不是合法的 JSON 格式",
                    ));
                }
            };

            // 2. 执行 Schema 校验
            if let Err(first_error) = self.validator.validate(&json_value) {
                log::warn!("RequestValidator: 请求体 JSON Schema 校验失败");

                if self.verbose_error {
                    let mut errors = Vec::new();
                    // 收集所有校验错误
                    for err in self.validator.iter_errors(&json_value) {
                        errors.push(SchemaErrorItem {
                            path: err.instance_path.to_string(),
                            message: err.to_string(),
                        });
                    }
                    if errors.is_empty() {
                        errors.push(SchemaErrorItem {
                            path: first_error.instance_path.to_string(),
                            message: first_error.to_string(),
                        });
                    }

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

                    return Ok(PluginAction::ShortCircuit {
                        status: self.reject_status,
                        body: body_str.into(),
                        headers: None,
                    });
                } else {
                    return Ok(PluginAction::reject(
                        self.reject_status,
                        "SCHEMA_VALIDATION_FAILED",
                        "请求体未能通过 JSON Schema 规范校验",
                    ));
                }
            }
        }

        Ok(PluginAction::Continue)
    }
}

impl GatewayPluginWithConfig for RequestValidatorPlugin {
    type Config = RequestValidatorConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RequestValidatorPlugin>::new("RequestValidator") as &'static dyn PluginCreator
}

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
}
