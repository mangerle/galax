use async_trait::async_trait;
use pingora::proxy::Session;
use crate::traits::GatewayPlugin;
use galax_discovery::ServiceInstance;

/// 灰度流量分流与节点过滤插件。
pub struct GrayReleasePlugin {
    pub header_name: String,
}

impl GrayReleasePlugin {
    pub fn new(header_name: String) -> Self {
        Self { header_name }
    }
}

#[async_trait]
impl GatewayPlugin for GrayReleasePlugin {
    fn name(&self) -> &str {
        "GrayRelease"
    }

    async fn upstream_peer_filter(
        &self,
        session: &mut Session,
        instances: &mut Vec<ServiceInstance>,
    ) -> anyhow::Result<()> {
        let headers = &session.req_header().headers;
        if let Some(tag_value) = headers.get(&self.header_name) {
            if let Ok(tag) = tag_value.to_str() {
                // 仅保留实例 tags 列表中包含指定灰度标签的实例
                let tag_str = tag.to_string();
                instances.retain(|inst| inst.tags.contains(&tag_str));
            }
        }
        Ok(())
    }
}

use crate::traits::{GatewayPluginWithConfig, AutoPluginCreator, PluginCreator};
use serde::Deserialize;

#[derive(Deserialize)]
pub struct GrayReleaseConfig {
    pub header_name: String,
}

impl GatewayPluginWithConfig for GrayReleasePlugin {
    type Config = GrayReleaseConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(GrayReleasePlugin::new(
            config.header_name,
        )))
    }
}

inventory::submit! {
    &AutoPluginCreator::<GrayReleasePlugin>::new("GrayRelease") as &'static dyn PluginCreator
}
