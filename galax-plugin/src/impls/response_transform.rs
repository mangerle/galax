use super::transform_ops::{TransformOp, apply_all_transforms};
use crate::body_collector::{BodyBufferCollector, BufferResult};
use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use bytes::Bytes;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;

fn default_200_status() -> Vec<u16> {
    vec![200]
}

fn default_2mb() -> usize {
    2 * 1024 * 1024 // 默认 2MB
}

/// 响应体转换插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct ResponseTransformConfig {
    /// 字段操作列表，按顺序执行
    pub operations: Vec<TransformOp>,
    /// 触发转换的 HTTP 响应状态码列表，默认 [200]
    #[serde(default = "default_200_status")]
    pub status_codes: Vec<u16>,
    /// 响应体最大处理大小（字节），超过则截断停止转换，默认 2MB
    #[serde(default = "default_2mb")]
    pub max_body_size: usize,
}

/// 暂存在 GatewayCtx 中的转换状态
struct ResponseTransformState {
    collector: BodyBufferCollector,
}

/// 响应体转换插件：对上游 JSON 响应体执行字段级脱敏、重构、增删与重命名。
pub struct ResponseTransformPlugin {
    operations: Vec<TransformOp>,
    status_codes: Vec<u16>,
    max_body_size: usize,
}

impl ResponseTransformPlugin {
    pub fn new(config: ResponseTransformConfig) -> anyhow::Result<Self> {
        if config.max_body_size == 0 {
            anyhow::bail!("max_body_size 不能为 0");
        }

        Ok(Self {
            operations: config.operations,
            status_codes: config.status_codes,
            max_body_size: config.max_body_size,
        })
    }
}

#[async_trait]
impl GatewayPlugin for ResponseTransformPlugin {
    fn name(&self) -> &str {
        "ResponseTransform"
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        let status = upstream_response.status.as_u16();

        // 1. 检查状态码是否在白名单中
        if !self.status_codes.contains(&status) {
            return Ok(());
        }

        // 2. 检查 Content-Type 是否为 JSON
        let content_type = upstream_response
            .headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();

        let is_json = content_type.starts_with("application/json")
            || content_type.starts_with("application/problem+json")
            || content_type.contains("+json");

        if !is_json {
            return Ok(());
        }

        // 移除原始 Content-Length，因为修改后响应体长度会改变
        let _ = upstream_response.remove_header(http::header::CONTENT_LENGTH.as_str());

        let state = ResponseTransformState {
            collector: BodyBufferCollector::new(self.max_body_size),
        };
        ctx.set_state(state);

        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state) = ctx.get_state_mut::<ResponseTransformState>() else {
            return Ok(PluginAction::Continue);
        };

        match state.collector.collect_chunk(body, end_of_stream) {
            BufferResult::Buffering => {
                // 中间块扣留等待整体转换
                Ok(PluginAction::Continue)
            }
            BufferResult::Exceeded {
                current_len,
                limit,
            } => {
                log::warn!(
                    "ResponseTransform: 响应体大小 [{}] 超出 max_body_size [{}], 截断连接",
                    current_len,
                    limit
                );
                // 响应头已发出，无法修改状态码，通过 ShortCircuit 截断并终止连接
                Ok(PluginAction::ShortCircuit {
                    status: 0,
                    body: Bytes::new(),
                    headers: None,
                })
            }
            BufferResult::Completed(full_bytes) => {
                if full_bytes.is_empty() {
                    return Ok(PluginAction::Continue);
                }

                // 反序列化并执行转换
                match serde_json::from_slice::<serde_json::Value>(&full_bytes) {
                    Ok(mut root) => {
                        apply_all_transforms(&mut root, &self.operations);

                        // 重新序列化
                        match serde_json::to_vec(&root) {
                            Ok(new_bytes) => {
                                log::debug!(
                                    "ResponseTransform: 成功完成响应体转换, 原大小: {} 字节 -> 新大小: {} 字节",
                                    full_bytes.len(),
                                    new_bytes.len()
                                );
                                *body = Some(Bytes::from(new_bytes));
                            }
                            Err(e) => {
                                log::warn!("ResponseTransform: 重新序列化 JSON 失败: {:?}", e);
                                *body = Some(full_bytes);
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!(
                            "ResponseTransform: 解析响应体 JSON 失败, 跳过转换透传: {:?}",
                            e
                        );
                        *body = Some(full_bytes);
                    }
                }
                Ok(PluginAction::Continue)
            }
        }
    }
}

impl GatewayPluginWithConfig for ResponseTransformPlugin {
    type Config = ResponseTransformConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<ResponseTransformPlugin>::new("ResponseTransform") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_response_transform_config_deserialization() {
        let json = serde_json::json!({
            "operations": [
                {
                    "action": "remove",
                    "path": "$.user.password_hash"
                },
                {
                    "action": "set",
                    "path": "$.source",
                    "value": "api-gateway"
                }
            ],
            "status_codes": [200, 201],
            "max_body_size": 1048576
        });
        let config: ResponseTransformConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.operations.len(), 2);
        assert_eq!(config.status_codes, vec![200, 201]);
        assert_eq!(config.max_body_size, 1048576);

        let plugin = ResponseTransformPlugin::new(config);
        assert!(plugin.is_ok());
    }

    #[test]
    fn test_response_transform_streaming_and_exceeded() {
        let config = ResponseTransformConfig {
            operations: vec![TransformOp::Remove {
                path: "$.secret".to_string(),
            }],
            status_codes: vec![200],
            max_body_size: 30,
        };
        let plugin = ResponseTransformPlugin::new(config).unwrap();

        let (_client, server) = tokio::io::duplex(1024);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);
        let mut ctx = GatewayCtx::default();
        ctx.set_state(ResponseTransformState {
            collector: BodyBufferCollector::new(30),
        });

        // 块 1: 扣留
        let mut chunk1 = Some(Bytes::from_static(b"{\"secret\":\"123\","));
        let act1 = plugin
            .response_body_filter(&mut session, &mut chunk1, false, &mut ctx)
            .unwrap();
        assert_eq!(act1, PluginAction::Continue);
        assert!(chunk1.is_none());

        // 块 2: 结束，脱敏并写回
        let mut chunk2 = Some(Bytes::from_static(b"\"ok\":true}"));
        let act2 = plugin
            .response_body_filter(&mut session, &mut chunk2, true, &mut ctx)
            .unwrap();
        assert_eq!(act2, PluginAction::Continue);
        let transformed = chunk2.unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&transformed).unwrap();
        assert!(parsed.get("secret").is_none());
        assert_eq!(parsed["ok"], true);

        // 超限截断测试
        let mut ctx_overflow = GatewayCtx::default();
        ctx_overflow.set_state(ResponseTransformState {
            collector: BodyBufferCollector::new(10),
        });
        let mut big = Some(Bytes::from_static(b"123456789012345"));
        let act_overflow = plugin
            .response_body_filter(&mut session, &mut big, false, &mut ctx_overflow)
            .unwrap();
        match act_overflow {
            PluginAction::ShortCircuit { .. } => {}
            _ => panic!("超限应当返回 ShortCircuit 截断"),
        }
    }
}

