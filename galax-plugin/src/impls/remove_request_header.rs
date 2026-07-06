use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use pingora::proxy::Session;
use std::str::FromStr;

/// 删除请求头的前置插件。
pub struct RemoveRequestHeaderPlugin {
    pub keys: Vec<String>,
}

impl RemoveRequestHeaderPlugin {
    pub fn new(keys: Vec<String>) -> Self {
        Self { keys }
    }
}

#[async_trait]
impl GatewayPlugin for RemoveRequestHeaderPlugin {
    fn name(&self) -> &str {
        "RemoveRequestHeader"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        for key in &self.keys {
            if let Ok(header_name) = http::header::HeaderName::from_str(key) {
                session.req_header_mut().headers.remove(header_name);
            }
        }
        Ok(PluginAction::Continue)
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct RemoveRequestHeaderConfig {
    pub keys: Vec<String>,
}

impl GatewayPluginWithConfig for RemoveRequestHeaderPlugin {
    type Config = RemoveRequestHeaderConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(RemoveRequestHeaderPlugin::new(
            config.keys,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RemoveRequestHeaderPlugin>::new("RemoveRequestHeader") as &'static dyn PluginCreator
}
