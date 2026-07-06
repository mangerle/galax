use crate::context::GatewayCtx;
use crate::traits::GatewayPlugin;
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::str::FromStr;

/// 删除响应头的后置插件。
pub struct RemoveResponseHeaderPlugin {
    pub keys: Vec<String>,
}

impl RemoveResponseHeaderPlugin {
    pub fn new(keys: Vec<String>) -> Self {
        Self { keys }
    }
}

#[async_trait]
impl GatewayPlugin for RemoveResponseHeaderPlugin {
    fn name(&self) -> &str {
        "RemoveResponseHeader"
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        for key in &self.keys {
            if let Ok(header_name) = http::header::HeaderName::from_str(key) {
                // 必须用 remove_header 同步更新 header_name_map 与 HeaderMap,
                // 直接操作 headers 会绕过 CaseMap 维护,导致序列化时断言 panic
                upstream_response.remove_header(&header_name);
            }
        }
        Ok(())
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct RemoveResponseHeaderConfig {
    pub keys: Vec<String>,
}

impl GatewayPluginWithConfig for RemoveResponseHeaderPlugin {
    type Config = RemoveResponseHeaderConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(RemoveResponseHeaderPlugin::new(
            config.keys,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RemoveResponseHeaderPlugin>::new("RemoveResponseHeader") as &'static dyn PluginCreator
}
