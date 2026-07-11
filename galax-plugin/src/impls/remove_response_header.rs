use crate::context::GatewayCtx;
use crate::traits::GatewayPlugin;
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::str::FromStr;

/// 删除响应头的后置插件。
pub struct RemoveResponseHeaderPlugin {
    pub keys: Vec<http::header::HeaderName>,
}

impl RemoveResponseHeaderPlugin {
    pub fn new(keys_str: Vec<String>) -> anyhow::Result<Self> {
        let mut keys = Vec::with_capacity(keys_str.len());
        for key in keys_str {
            let header_name = http::header::HeaderName::from_str(&key)
                .map_err(|e| anyhow::anyhow!("无效的 Header 键 [{}]: {}", key, e))?;
            keys.push(header_name);
        }
        Ok(Self { keys })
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
        for header_name in &self.keys {
            // 必须用 remove_header 同步更新 header_name_map 与 HeaderMap,
            // 直接操作 headers 会绕过 CaseMap 维护,导致序列化时断言 panic
            upstream_response.remove_header(header_name);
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
        let plugin = RemoveResponseHeaderPlugin::new(config.keys)?;
        Ok(std::sync::Arc::new(plugin))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RemoveResponseHeaderPlugin>::new("RemoveResponseHeader") as &'static dyn PluginCreator
}
