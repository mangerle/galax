use crate::context::GatewayCtx;
use crate::traits::GatewayPlugin;
use async_trait::async_trait;
use galax_discovery::ServiceInstance;
use pingora::proxy::Session;
use std::sync::Arc;

/// 灰度流量分流与节点过滤插件。
pub struct GrayReleasePlugin {
    pub header_name: http::header::HeaderName,
}

impl GrayReleasePlugin {
    pub fn new(header_name: String) -> anyhow::Result<Self> {
        let h_name = http::header::HeaderName::from_str(&header_name)?;
        Ok(Self {
            header_name: h_name,
        })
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
        instances: &mut Vec<Arc<ServiceInstance>>,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        let headers = &session.req_header().headers;
        if let Some(tag) = headers.get(&self.header_name).and_then(|v| v.to_str().ok()) {
            // 仅保留实例 tags 列表中包含指定灰度标签的实例（零分配借用比对）
            instances.retain(|inst| inst.tags.iter().any(|t| t == tag));
        }
        Ok(())
    }
}

use crate::traits::{AutoPluginCreator, GatewayPluginWithConfig, PluginCreator};
use serde::Deserialize;
use std::str::FromStr;

#[derive(Deserialize)]
pub struct GrayReleaseConfig {
    pub header_name: String,
}

impl GatewayPluginWithConfig for GrayReleasePlugin {
    type Config = GrayReleaseConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(GrayReleasePlugin::new(
            config.header_name,
        )?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<GrayReleasePlugin>::new("GrayRelease") as &'static dyn PluginCreator
}
