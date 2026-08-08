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
    /// 未找到匹配节点时是否回退基线(无标签)节点,默认 true。
    /// 与 CanarySplit/TrafficColoration 的 auto_fallback 语义一致:
    /// false 时清空实例列表(请求 503),true 时回退无标签节点。
    pub auto_fallback: bool,
}

impl GrayReleasePlugin {
    pub fn new(header_name: String, meta_key: String, auto_fallback: bool) -> anyhow::Result<Self> {
        let h_name = http::header::HeaderName::from_str(&header_name)?;
        Ok(Self {
            header_name: h_name,
            meta_key,
            auto_fallback,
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
            if instances.is_empty() && self.auto_fallback {
                // 泳道中未找到匹配节点:降级回退到无染色标签的基线主干节点
                // (与 TrafficColoration 同族语义;旧实现直接清空 → 503,
                // 标签写错一次即全量 503,运维无兜底)。
                log::warn!(
                    "GrayRelease: 未找到 [{}={}] 的节点,降级回退到无标签基线节点",
                    self.meta_key,
                    tag
                );
                instances.retain(|inst| {
                    inst.metadata
                        .get(&self.meta_key)
                        .map(|v| v.trim().is_empty())
                        .unwrap_or(true)
                });
            } else if instances.is_empty() {
                log::warn!(
                    "GrayRelease: 未找到 [{}={}] 的节点且禁用自动回退,请求拒绝",
                    self.meta_key,
                    tag
                );
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct GrayReleaseConfig {
    pub header_name: String,
    pub meta_key: String,
    /// 未找到匹配节点时回退基线节点(默认 true);false 时清空实例列表(503)
    #[serde(default = "default_true")]
    pub auto_fallback: bool,
}

fn default_true() -> bool {
    true
}

impl GatewayPluginWithConfig for GrayReleasePlugin {
    type Config = GrayReleaseConfig;

    fn create_with_config(
        config: Self::Config,
    ) -> anyhow::Result<std::sync::Arc<dyn GatewayPlugin>> {
        Ok(std::sync::Arc::new(GrayReleasePlugin::new(
            config.header_name,
            config.meta_key,
            config.auto_fallback,
        )?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<GrayReleasePlugin>::new("GrayRelease") as &'static dyn PluginCreator
}
