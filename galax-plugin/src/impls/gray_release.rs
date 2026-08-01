use crate::context::GatewayCtx;
use crate::traits::{AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginCreator};
use async_trait::async_trait;
use galax_discovery::ServiceInstance;
use pingora::proxy::Session;
use serde::Deserialize;
use std::str::FromStr;
use std::sync::Arc;

/// 灰度流量分流与节点过滤插件。
pub struct GrayReleasePlugin {
    pub header_name: http::header::HeaderName,
    pub meta_key: String,
}

impl GrayReleasePlugin {
    pub fn new(header_name: String, meta_key: String) -> anyhow::Result<Self> {
        let h_name = http::header::HeaderName::from_str(&header_name)?;
        Ok(Self {
            header_name: h_name,
            meta_key,
        })
    }
}

#[async_trait]
impl GatewayPlugin for GrayReleasePlugin {
    fn name(&self) -> &str {
        "GrayRelease"
    }

    fn has_upstream_peer_filter(&self) -> bool {
        true
    }

    async fn upstream_peer_filter(
        &self,
        session: &mut Session,
        instances: &mut Vec<Arc<ServiceInstance>>,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        let headers = &session.req_header().headers;
        if let Some(tag) = headers.get(&self.header_name).and_then(|v| v.to_str().ok()) {
            // 仅保留 metadata[meta_key] 等于请求头值的实例(精确匹配,避免跨 key 误命中)
            instances.retain(|inst| {
                inst.metadata
                    .get(&self.meta_key)
                    .map(|v| v.as_str() == tag)
                    .unwrap_or(false)
            });
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct GrayReleaseConfig {
    pub header_name: String,
    pub meta_key: String,
}

impl GatewayPluginWithConfig for GrayReleasePlugin {
    type Config = GrayReleaseConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(GrayReleasePlugin::new(
            config.header_name,
            config.meta_key,
        )?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<GrayReleasePlugin>::new("GrayRelease") as &'static dyn PluginCreator
}
