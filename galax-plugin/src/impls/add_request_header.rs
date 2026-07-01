use async_trait::async_trait;
use pingora::proxy::Session;
use crate::traits::GatewayPlugin;

/// 添加请求头的前置插件。
pub struct AddRequestHeaderFilter {
    pub name: String,
    pub value: String,
}

impl AddRequestHeaderFilter {
    pub fn new(name: String, value: String) -> Self {
        Self { name, value }
    }
}

#[async_trait]
impl GatewayPlugin for AddRequestHeaderFilter {
    fn name(&self) -> &str {
        "AddRequestHeader"
    }

    async fn request_filter(&self, session: &mut Session) -> anyhow::Result<bool> {
        use std::str::FromStr;
        let header_name = http::header::HeaderName::from_str(&self.name)
            .map_err(|e| anyhow::anyhow!("无效的 Header 键: {}", e))?;
        let header_value = http::header::HeaderValue::from_str(&self.value)
            .map_err(|e| anyhow::anyhow!("无效的 Header 值: {}", e))?;
        session
            .req_header_mut()
            .insert_header(header_name, header_value)
            .map_err(|e| anyhow::anyhow!("插入请求头失败: {:?}", e))?;
        Ok(true)
    }
}

use crate::traits::{GatewayPluginWithConfig, AutoPluginCreator, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct AddRequestHeaderConfig {
    pub key: String,
    pub value: String,
}

impl GatewayPluginWithConfig for AddRequestHeaderFilter {
    type Config = AddRequestHeaderConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(AddRequestHeaderFilter::new(
            config.key,
            config.value,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<AddRequestHeaderFilter>::new("AddRequestHeader") as &'static dyn PluginCreator
}
