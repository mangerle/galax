use super::transform_ops::{TransformOp, apply_all_transforms};
use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginPhases};
use async_trait::async_trait;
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
fn transform_json_bytes(raw: &[u8], operations: &[TransformOp]) -> Option<Vec<u8>> {
    match serde_json::from_slice::<serde_json::Value>(raw) {
        Ok(mut root) => {
            apply_all_transforms(&mut root, operations);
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
    operations: Arc<Vec<TransformOp>>,
    max_body_size: usize,
}

impl RequestTransformPlugin {
    pub fn new(config: RequestTransformConfig) -> anyhow::Result<Self> {
        if config.max_body_size == 0 {
            anyhow::bail!("max_body_size 不能为 0");
        }

        Ok(Self {
            operations: Arc::new(config.operations),
            max_body_size: config.max_body_size,
        })
    }
}

#[async_trait]
impl GatewayPlugin for RequestTransformPlugin {
    fn name(&self) -> &str {
        "RequestTransform"
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let req_header = session.req_header();

        // 1. 无 body 方法跳过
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

        // 2. 若请求体已被压缩（存在非 identity 的 Content-Encoding），跳过 JSON 转换
        if let Some(encoding) = req_header
            .headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
        {
            let trimmed = encoding.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("identity") {
                return Ok(PluginAction::Continue);
            }
        }

        // 3. 检查 Content-Type：非 JSON 请求跳过转换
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
                    "RequestTransform: 请求体大小 [{}] 超出 max_body_size [{}] 字节限制",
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

        // 移除原始 Content-Length，因为转换后请求体长度可能改变
        let req_header_mut = session.req_header_mut();
        let _ = req_header_mut.remove_header(http::header::CONTENT_LENGTH.as_str());

        let state = RequestTransformState {
            collector: BodyBufferCollector::new(self.max_body_size),
        };

        ctx.set_state(state);

        Ok(PluginAction::Continue)
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state) = ctx.get_state_mut::<RequestTransformState>() else {
            return Ok(PluginAction::Continue);
        };

        match state.collector.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => {
                // 中间块扣留等待完整接收后转换
                Ok(PluginAction::Continue)
            }
            BufferResult::Exceeded { current_len, limit } => {
                log::warn!(
                    "RequestTransform: 请求体大小 [{}] 超出 max_body_size [{}], 触发拒绝",
                    current_len,
                    limit
                );
                Ok(PluginAction::reject(
                    413,
                    "Payload Too Large",
                    &format!("请求体大小超过转换上限 ({} 字节)", limit),
                ))
            }
            BufferResult::Completed(full_bytes) => {
                if full_bytes.is_empty() {
                    return Ok(PluginAction::Continue);
                }

                let orig_len = full_bytes.len();
                let ops = self.operations.clone();
                let transformed = if orig_len > BLOCKING_TRANSFORM_THRESHOLD {
                    let bytes_clone = full_bytes.clone();
                    tokio::task::spawn_blocking(move || transform_json_bytes(&bytes_clone, &ops))
                        .await
                        .unwrap_or_else(|e| {
                            log::warn!("RequestTransform: spawn_blocking 任务异常: {:?}", e);
                            None
                        })
                } else {
                    transform_json_bytes(&full_bytes, &ops)
                };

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
            }
        }
    }
}

impl GatewayPluginWithConfig for RequestTransformPlugin {
    type Config = RequestTransformConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

crate::register_plugin!(RequestTransformPlugin, "RequestTransform");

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
        let mut ctx = GatewayCtx::default();
        ctx.set_state(RequestTransformState {
            collector: BodyBufferCollector::new(20),
        });

        // 块 1: 扣留
        let mut chunk1 = Some(Bytes::from_static(b"{\"a\":"));
        let act1 = plugin
            .request_body_filter(&mut session, &mut chunk1, false, &mut ctx)
            .await
            .unwrap();
        assert_eq!(act1, PluginAction::Continue);
        assert!(chunk1.is_none());

        // 块 2: 结束，转换并写回
        let mut chunk2 = Some(Bytes::from_static(b"1}"));
        let act2 = plugin
            .request_body_filter(&mut session, &mut chunk2, true, &mut ctx)
            .await
            .unwrap();
        assert_eq!(act2, PluginAction::Continue);
        let transformed = chunk2.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&transformed).unwrap();
        assert_eq!(parsed["tag"], "v1");
        assert_eq!(parsed["a"], 1);

        // 超限测试
        let mut ctx_overflow = GatewayCtx::default();
        ctx_overflow.set_state(RequestTransformState {
            collector: BodyBufferCollector::new(10),
        });
        let mut big = Some(Bytes::from_static(b"123456789012345"));
        let act_overflow = plugin
            .request_body_filter(&mut session, &mut big, false, &mut ctx_overflow)
            .await
            .unwrap();
        match act_overflow {
            PluginAction::ShortCircuit { status, .. } => assert_eq!(status, 413),
            _ => panic!("超限应当返回 413"),
        }
    }
}
