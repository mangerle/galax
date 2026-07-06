use crate::context::GatewayCtx;
use crate::traits::GatewayPlugin;
use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use std::collections::HashMap;
use std::str::FromStr;

/// 添加响应头的后置插件（若已存在同名头则追加）。
pub struct AddResponseHeaderPlugin {
    pub headers: HashMap<String, String>,
}

impl AddResponseHeaderPlugin {
    pub fn new(headers: HashMap<String, String>) -> Self {
        Self { headers }
    }
}

#[async_trait]
impl GatewayPlugin for AddResponseHeaderPlugin {
    fn name(&self) -> &str {
        "AddResponseHeader"
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        for (k, v) in &self.headers {
            let header_name = http::header::HeaderName::from_str(k)
                .map_err(|e| anyhow::anyhow!("无效的 Header 键 [{}]: {}", k, e))?;
            let header_value = http::header::HeaderValue::from_str(v)
                .map_err(|e| anyhow::anyhow!("无效的 Header 值 [{}]: {}", v, e))?;
            upstream_response.headers.append(header_name, header_value);
        }
        Ok(())
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct AddResponseHeaderConfig {
    pub headers: HashMap<String, String>,
}

impl GatewayPluginWithConfig for AddResponseHeaderPlugin {
    type Config = AddResponseHeaderConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(AddResponseHeaderPlugin::new(
            config.headers,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<AddResponseHeaderPlugin>::new("AddResponseHeader") as &'static dyn PluginCreator
}
