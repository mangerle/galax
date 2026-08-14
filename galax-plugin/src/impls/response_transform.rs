use super::transform_ops::{TransformOp, apply_all_transforms};
use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use bytes::Bytes;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashMap;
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
    /// 响应体最大处理大小（字节），超过则跳过转换直接透传，默认 2MB
    #[serde(default = "default_2mb")]
    pub max_body_size: usize,
}

/// 暂存在 GatewayCtx.protocol_state 中的转换状态
struct ResponseTransformState {
    injected_headers: HashMap<String, String>,
    body_buffer: Vec<u8>,
    skipped: bool,
}

/// 响应体转换插件：对上游 JSON 响应体执行字段级脱敏、重构、增删与 Header 注入。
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

        // 3. 提取 InjectHeader 所需的响应头
        let mut injected_headers = HashMap::new();
        for op in &self.operations {
            if let TransformOp::InjectHeader { header, .. } = op {
                if let Some(val) = upstream_response.headers.get(header) {
                    if let Ok(v_str) = val.to_str() {
                        injected_headers.insert(header.clone(), v_str.to_string());
                    }
                }
            }
        }

        // 移除原始 Content-Length，因为修改后响应体长度会改变
        let _ = upstream_response.remove_header(http::header::CONTENT_LENGTH.as_str());

        let state = ResponseTransformState {
            injected_headers,
            body_buffer: Vec::new(),
            skipped: false,
        };
        ctx.protocol_state = Some(Box::new(state));

        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let Some(state_any) = &mut ctx.protocol_state else {
            return Ok(PluginAction::Continue);
        };

        let Some(state) = state_any.downcast_mut::<ResponseTransformState>() else {
            return Ok(PluginAction::Continue);
        };

        if state.skipped {
            return Ok(PluginAction::Continue);
        }

        if let Some(chunk) = body {
            if state.body_buffer.len() + chunk.len() > self.max_body_size {
                log::warn!(
                    "ResponseTransform: 响应体超过 max_body_size [{}], 跳过转换直接透传",
                    self.max_body_size
                );
                state.skipped = true;
                state.body_buffer.clear();
                return Ok(PluginAction::Continue);
            }
            state.body_buffer.extend_from_slice(chunk);
        }

        if end_of_stream && !state.skipped {
            if state.body_buffer.is_empty() {
                return Ok(PluginAction::Continue);
            }

            // 反序列化并执行转换
            match serde_json::from_slice::<serde_json::Value>(&state.body_buffer) {
                Ok(mut root) => {
                    apply_all_transforms(&mut root, &self.operations, &state.injected_headers);

                    // 重新序列化
                    match serde_json::to_vec(&root) {
                        Ok(new_bytes) => {
                            log::debug!(
                                "ResponseTransform: 成功完成响应体转换, 原大小: {} 字节 -> 新大小: {} 字节",
                                state.body_buffer.len(),
                                new_bytes.len()
                            );
                            *body = Some(Bytes::from(new_bytes));
                        }
                        Err(e) => {
                            log::warn!("ResponseTransform: 重新序列化 JSON 失败: {:?}", e);
                            *body = Some(Bytes::from(std::mem::take(&mut state.body_buffer)));
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "ResponseTransform: 解析响应体 JSON 失败, 跳过转换透传: {:?}",
                        e
                    );
                    *body = Some(Bytes::from(std::mem::take(&mut state.body_buffer)));
                }
            }
        } else if !end_of_stream && !state.skipped {
            // 在未到达 end_of_stream 且未超限时，扣住数据块等待整体完成转换
            *body = None;
        }

        Ok(PluginAction::Continue)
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
}
