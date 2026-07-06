use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, PluginAction};
use async_trait::async_trait;
use pingora::proxy::Session;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

pub struct RedirectPlugin {
    status: u16,
    location: String,
}

impl RedirectPlugin {
    pub fn new(status: u16, location: String) -> Self {
        Self { status, location }
    }
}

#[async_trait]
impl GatewayPlugin for RedirectPlugin {
    fn name(&self) -> &str {
        "Redirect"
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<PluginAction> {
        let _ = session;
        log::debug!(
            "Redirect 插件触发，将请求重定向至: [{}], 状态码: {}",
            self.location,
            self.status
        );

        let mut headers = HashMap::new();
        headers.insert("Location".to_string(), self.location.clone());

        Ok(PluginAction::ShortCircuit {
            status: self.status,
            body: String::new(),
            headers: Some(headers),
        })
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};

#[derive(Deserialize)]
pub struct RedirectConfig {
    pub status: Option<u16>,
    pub location: String,
}

impl GatewayPluginWithConfig for RedirectPlugin {
    type Config = RedirectConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        let status = config.status.unwrap_or(302);
        if !(300..=399).contains(&status) {
            return Err(anyhow::anyhow!(
                "重定向状态码必须为 3xx 范围，例如 301, 302, 307, 308"
            ));
        }
        Ok(Arc::new(RedirectPlugin::new(status, config.location)))
    }
}

inventory::submit! {
    &AutoPluginCreator::<RedirectPlugin>::new("Redirect") as &'static dyn PluginCreator
}
