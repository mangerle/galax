use super::transform_ops::{
    CompiledTransformOp, TransformOp, apply_compiled_transforms, compile_transforms,
};
use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::PluginCtx;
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

/// 暂存在 GatewayCtx 中的转换状态
struct RequestTransformState {
    collector: BodyBufferCollector,
}

/// 异步卸载阈值：请求体超过 16KB 时移交 `spawn_blocking` 执行 JSON 解析与序列化
const BLOCKING_TRANSFORM_THRESHOLD: usize = 16 * 1024;

/// 同步执行请求体 JSON 解析、字段转换与重新序列化
fn transform_json_bytes(raw: &[u8], operations: &[CompiledTransformOp]) -> Option<Vec<u8>> {
    match serde_json::from_slice::<serde_json::Value>(raw) {
        Ok(mut root) => {
            apply_compiled_transforms(&mut root, operations);
            match serde_json::to_vec(&root) {
                Ok(new_bytes) => Some(new_bytes),
                Err(e) => {
                    log::warn!("RequestTransform: 重新序列化 JSON 失败: {:?}", e);
                    None
                }
            }
        }
        Err(e) => {
            log::warn!(
                "RequestTransform: 解析请求体 JSON 失败, 跳过转换透传: {:?}",
                e
            );
            None
        }
    }
}

/// 请求体转换插件：对下游 JSON 请求体执行字段级的增删改与重命名。
pub struct RequestTransformPlugin {
    operations: Arc<Vec<CompiledTransformOp>>,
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

        Ok(Self {
            operations: Arc::new(compile_transforms(&config.operations)),
            max_body_size: config.max_body_size,
            body_budget: BodyBudgetCell::default(),
        })
    }
}

impl GatewayPlugin for RequestTransformPlugin {
    fn name(&self) -> &str {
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
        let req_header = session.req_header();

        if matches!(
            req_header.method,
            http::Method::GET
                | http::Method::HEAD
                | http::Method::DELETE
                | http::Method::OPTIONS
                | http::Method::TRACE
        ) {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        }

        if let Some(encoding) = req_header
            .headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
        {
            let trimmed = encoding.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("identity") {
                return HookOutput::Ready(Ok(PluginAction::Continue));
            }
        }

        let content_type = req_header
            .headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();

        let is_json = content_type.starts_with("application/json")
            || content_type.starts_with("application/problem+json")
            || content_type.contains("+json");

        if !is_json {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        }

        if let Some(content_length) = req_header
            .headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            && content_length > self.max_body_size
        {
            log::warn!(
                "RequestTransform: 请求体大小 [{}] 超出 max_body_size [{}] 字节限制",
                content_length,
                self.max_body_size
            );
            return HookOutput::Ready(Ok(PluginAction::reject(
                413,
                "Payload Too Large",
                &format!("请求体大小超出限制，最大允许 {} 字节", self.max_body_size),
            )));
        }

        let req_header_mut = session.req_header_mut();
        let _ = req_header_mut.remove_header(http::header::CONTENT_LENGTH.as_str());

        let state = RequestTransformState {
            collector: BodyBufferCollector::with_budget(self.max_body_size, self.body_budget.get()),
        };
        ctx.set_state(state);

        HookOutput::Ready(Ok(PluginAction::Continue))
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let Some(state) = ctx.get_state_mut::<RequestTransformState>() else {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        };

        match state.collector.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => HookOutput::Ready(Ok(PluginAction::Continue)),
            BufferResult::BudgetExhausted => {
                log::warn!("RequestTransform: 全局 Body 缓冲内存配额耗尽，返回 503");
                HookOutput::Ready(Ok(PluginAction::reject(
                    503,
                    "Service Unavailable",
                    "全局 Body 缓冲内存配额耗尽，请稍后重试",
                )))
            }
            BufferResult::Exceeded { current_len, limit } => {
                log::warn!(
                    "RequestTransform: 请求体大小 [{}] 超出 max_body_size [{}], 触发拒绝",
                    current_len,
                    limit
                );
                HookOutput::Ready(Ok(PluginAction::reject(
                    413,
                    "Payload Too Large",
                    &format!("请求体大小超过转换上限 ({} 字节)", limit),
                )))
            }
            BufferResult::Completed(full_bytes) => {
                if full_bytes.is_empty() {
                    return HookOutput::Ready(Ok(PluginAction::Continue));
                }

                let orig_len = full_bytes.len();
                let ops = self.operations.clone();
                if orig_len > BLOCKING_TRANSFORM_THRESHOLD {
                    return HookOutput::pending(async move {
                        let bytes_clone = full_bytes.clone();
                        let transformed = tokio::task::spawn_blocking(move || {
                            transform_json_bytes(&bytes_clone, &ops)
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

                match transform_json_bytes(&full_bytes, &ops) {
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

        let (_client, server) = tokio::io::duplex(1024);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);
        let mut ctx = PluginCtx::default();
        ctx.set_state(RequestTransformState {
            collector: BodyBufferCollector::new(20),
        });

        // 块 1: 扣留
        let mut chunk1 = Some(Bytes::from_static(b"{\"a\":"));
        let act1 = plugin
            .request_body_filter(&mut session, &mut chunk1, false, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert_eq!(act1, PluginAction::Continue);
        assert!(chunk1.is_none());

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
        let mut ctx_overflow = PluginCtx::default();
        ctx_overflow.set_state(RequestTransformState {
            collector: BodyBufferCollector::new(10),
        });
        let mut big = Some(Bytes::from_static(b"123456789012345"));
        let act_overflow = plugin
            .request_body_filter(&mut session, &mut big, false, &mut ctx_overflow)
            .resolve()
            .await
            .unwrap();
        match act_overflow {
            PluginAction::ShortCircuit { status, .. } => assert_eq!(status, 413),
            _ => panic!("超限应当返回 413"),
        }
    }
}
