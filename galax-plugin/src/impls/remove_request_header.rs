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
                // 必须用 remove_header 同步更新 header_name_map 与 HeaderMap,
                // 直接操作 headers 会绕过 CaseMap 维护,导致序列化时断言 panic
                session.req_header_mut().remove_header(&header_name);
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
