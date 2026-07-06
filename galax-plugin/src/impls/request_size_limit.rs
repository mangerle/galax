use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use pingora::proxy::Session;
use serde::Deserialize;
use std::sync::Arc;

pub struct RequestSizeLimitPlugin {
    max_size: u64,
}

impl RequestSizeLimitPlugin {
    pub fn new(max_size: u64) -> Self {
        Self { max_size }
    }
}

#[async_trait]
impl GatewayPlugin for RequestSizeLimitPlugin {
    fn name(&self) -> &str {
        "RequestSizeLimit"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let req_header = session.req_header();

        // 尝试从 Content-Length 头中获取请求体大小
        let content_length = req_header
            .headers
            .get("Content-Length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        if let Some(size) = content_length
            && size > self.max_size
        {
            log::warn!(
                "RequestSizeLimit 插件拦截: 请求体大小为 [{}] 字节，超出最大限制 [{}] 字节",
                size,
                self.max_size
            );
            return Ok(PluginAction::ShortCircuit {
                status: 413, // 413 Payload Too Large
                body: format!(
                    "{{\"error\": \"Payload Too Large\", \"message\": \"请求体大小超出限额，最大允许 {} 字节\"}}",
                    self.max_size
                ),
                headers: None,
            });
        }

        Ok(PluginAction::Continue)
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};

#[derive(Deserialize)]
pub struct RequestSizeLimitConfig {
    pub max_size: u64,
}

impl GatewayPluginWithConfig for RequestSizeLimitPlugin {
    type Config = RequestSizeLimitConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(RequestSizeLimitPlugin::new(config.max_size)))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RequestSizeLimitPlugin>::new("RequestSizeLimit") as &'static dyn PluginCreator
}
