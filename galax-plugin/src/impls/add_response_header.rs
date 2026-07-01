use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use crate::traits::GatewayPlugin;

/// 添加响应头的后置插件。
pub struct AddResponseHeaderFilter {
    pub name: String,
    pub value: String,
}

impl AddResponseHeaderFilter {
    pub fn new(name: String, value: String) -> Self {
        Self { name, value }
    }
}

#[async_trait]
impl GatewayPlugin for AddResponseHeaderFilter {
    fn name(&self) -> &str {
        "AddResponseHeader"
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
    ) -> anyhow::Result<()> {
        use std::str::FromStr;
        let header_name = http::header::HeaderName::from_str(&self.name)
            .map_err(|e| anyhow::anyhow!("无效的 Header 键: {}", e))?;
        let header_value = http::header::HeaderValue::from_str(&self.value)
            .map_err(|e| anyhow::anyhow!("无效的 Header 值: {}", e))?;
        upstream_response
            .insert_header(header_name, header_value)
            .map_err(|e| anyhow::anyhow!("插入响应头失败: {:?}", e))?;
        Ok(())
    }
}

use crate::traits::{GatewayPluginWithConfig, AutoPluginCreator, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct AddResponseHeaderConfig {
    pub key: String,
    pub value: String,
}

impl GatewayPluginWithConfig for AddResponseHeaderFilter {
    type Config = AddResponseHeaderConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(AddResponseHeaderFilter::new(
            config.key,
            config.value,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<AddResponseHeaderFilter>::new("AddResponseHeader") as &'static dyn PluginCreator
}
