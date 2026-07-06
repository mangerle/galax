use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use pingora::proxy::Session;
use std::collections::HashMap;
use std::str::FromStr;

/// 添加请求头的前置插件（若已存在同名头则追加）。
pub struct AddRequestHeaderPlugin {
    pub headers: HashMap<String, String>,
}

impl AddRequestHeaderPlugin {
    pub fn new(headers: HashMap<String, String>) -> Self {
        Self { headers }
    }
}

#[async_trait]
impl GatewayPlugin for AddRequestHeaderPlugin {
    fn name(&self) -> &str {
        "AddRequestHeader"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        for (k, v) in &self.headers {
            let header_name = http::header::HeaderName::from_str(k)
                .map_err(|e| anyhow::anyhow!("无效的 Header 键 [{}]: {}", k, e))?;
            let header_value = http::header::HeaderValue::from_str(v)
                .map_err(|e| anyhow::anyhow!("无效的 Header 值 [{}]: {}", v, e))?;
            session
                .req_header_mut()
                .headers
                .append(header_name, header_value);
        }
        Ok(PluginAction::Continue)
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct AddRequestHeaderConfig {
    pub headers: HashMap<String, String>,
}

impl GatewayPluginWithConfig for AddRequestHeaderPlugin {
    type Config = AddRequestHeaderConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(AddRequestHeaderPlugin::new(
            config.headers,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<AddRequestHeaderPlugin>::new("AddRequestHeader") as &'static dyn PluginCreator
}
