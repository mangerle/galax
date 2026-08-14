use super::transform_ops::{TransformOp, apply_all_transforms};
use crate::context::GatewayCtx;
use crate::traits::{
    AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginAction, PluginCreator,
};
use async_trait::async_trait;
use bytes::Bytes;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

fn default_2mb() -> usize {
    2 * 1024 * 1024 // 默认 2MB
}

/// 请求体转换插件配置
#[derive(Debug, Clone, Deserialize)]
pub struct RequestTransformConfig {
    /// 字段操作列表，按顺序执行
    pub operations: Vec<TransformOp>,
    /// 请求体最大处理大小（字节），超过则跳过转换直接透传，默认 2MB
    #[serde(default = "default_2mb")]
    pub max_body_size: usize,
}

/// 暂存在 GatewayCtx.protocol_state 中的转换状态
struct RequestTransformState {
    injected_headers: HashMap<String, String>,
    body_buffer: Vec<u8>,
    skipped: bool,
}

/// 请求体转换插件：对下游 JSON 请求体执行字段级的增删改查与 Header 注入。
pub struct RequestTransformPlugin {
    operations: Vec<TransformOp>,
    max_body_size: usize,
}

impl RequestTransformPlugin {
    pub fn new(config: RequestTransformConfig) -> anyhow::Result<Self> {
        if config.max_body_size == 0 {
            anyhow::bail!("max_body_size 不能为 0");
        }

        Ok(Self {
            operations: config.operations,
            max_body_size: config.max_body_size,
        })
    }
}

#[async_trait]
impl GatewayPlugin for RequestTransformPlugin {
    fn name(&self) -> &str {
        "RequestTransform"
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

        // 2. 检查 Content-Type：非 JSON 请求跳过转换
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

        // 3. 提前提取需要注入的请求头值
        let mut injected_headers = HashMap::new();
        for op in &self.operations {
            if let TransformOp::InjectHeader { header, .. } = op {
                if let Some(val) = req_header.headers.get(header) {
                    if let Ok(v_str) = val.to_str() {
                        injected_headers.insert(header.clone(), v_str.to_string());
                    }
                }
            }
        }

        let state = RequestTransformState {
            injected_headers,
            body_buffer: Vec::new(),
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

        let Some(state) = state_any.downcast_mut::<RequestTransformState>() else {
            return Ok(PluginAction::Continue);
        };

        if state.skipped {
            return Ok(PluginAction::Continue);
        }

        if let Some(chunk) = body {
            if state.body_buffer.len() + chunk.len() > self.max_body_size {
                log::warn!(
                    "RequestTransform: 请求体超过 max_body_size [{}], 跳过转换直接透传",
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
                                "RequestTransform: 成功完成请求体转换, 原大小: {} 字节 -> 新大小: {} 字节",
                                state.body_buffer.len(),
                                new_bytes.len()
                            );
                            *body = Some(Bytes::from(new_bytes));
                        }
                        Err(e) => {
                            log::warn!("RequestTransform: 重新序列化 JSON 失败: {:?}", e);
                            *body = Some(Bytes::from(std::mem::take(&mut state.body_buffer)));
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "RequestTransform: 解析请求体 JSON 失败, 跳过转换透传: {:?}",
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

impl GatewayPluginWithConfig for RequestTransformPlugin {
    type Config = RequestTransformConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RequestTransformPlugin>::new("RequestTransform") as &'static dyn PluginCreator
}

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
                },
                {
                    "action": "inject_header",
                    "header": "X-User-Id",
                    "path": "$.context.user_id"
                }
            ],
            "max_body_size": 1048576
        });
        let config: RequestTransformConfig = serde_json::from_value(json).unwrap();
        assert_eq!(config.operations.len(), 4);
        assert_eq!(config.max_body_size, 1048576);

        let plugin = RequestTransformPlugin::new(config);
        assert!(plugin.is_ok());
    }
}
