use crate::context::GatewayCtx;
use crate::traits::{GatewayPlugin, GatewayPluginWithConfig, PluginPhases};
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

    fn phases(&self) -> PluginPhases {
        PluginPhases::UPSTREAM_PEER_FILTER
    }

    async fn upstream_peer_filter(
        &self,
        session: &mut Session,
        instances: &mut Vec<Arc<ServiceInstance>>,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        let headers = &session.req_header().headers;
        if let Some(tag) = headers.get(&self.header_name).and_then(|v| v.to_str().ok()) {
            // 两阶段计数与原地 retain 零克隆模式 (问题 18)
            let mut matched_count = 0usize;
            let mut baseline_count = 0usize;
            for inst in instances.iter() {
                match inst.metadata.get(&self.meta_key) {
                    Some(v) if v.as_str() == tag => matched_count += 1,
                    Some(v) if v.trim().is_empty() => baseline_count += 1,
                    None => baseline_count += 1,
                    Some(_) => {}
                }
            }

            if matched_count > 0 {
                // 存在目标灰度标签节点，原地过滤保留
                instances.retain(|inst| {
                    inst.metadata
                        .get(&self.meta_key)
                        .map(|v| v.as_str() == tag)
                        .unwrap_or(false)
                });
            } else if self.auto_fallback {
                // 泳道中未找到匹配节点:降级回退到无染色标签的基线主干节点 (BUG-1)
                log::warn!(
                    "GrayRelease: 未找到 [{}={}] 的节点,降级回退到无标签基线节点 (基线数: {})",
                    self.meta_key,
                    tag,
                    baseline_count
                );
                instances.retain(|inst| {
                    inst.metadata
                        .get(&self.meta_key)
                        .map(|v| v.trim().is_empty())
                        .unwrap_or(true)
                });
            } else {
                log::warn!(
                    "GrayRelease: 未找到 [{}={}] 的节点且禁用自动回退,请求拒绝",
                    self.meta_key,
                    tag
                );
                instances.clear();
            }
        }
        Ok(())
    }

    fn has_upstream_peer_filter(&self) -> bool {
        true
    }
}

#[derive(Deserialize)]
pub struct GrayReleaseConfig {
    pub header_name: String,
    pub meta_key: String,
    /// 未找到匹配节点时回退基线节点(默认 true);false 时清空实例列表(503)
    #[serde(default = "crate::impls::default_true")]
    pub auto_fallback: bool,
}

impl GatewayPluginWithConfig for GrayReleasePlugin {
    type Config = GrayReleaseConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(GrayReleasePlugin::new(
            config.header_name,
            config.meta_key,
            config.auto_fallback,
        )?))
    }
}

crate::register_plugin!(GrayReleasePlugin, "GrayRelease");

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn test_gray_release_auto_fallback() {
        let plugin =
            GrayReleasePlugin::new("x-version".to_string(), "version".to_string(), true).unwrap();

        let mut meta_v1 = HashMap::new();
        meta_v1.insert("version".to_string(), "v1".to_string());
        let inst_v1 = Arc::new(ServiceInstance {
            instance_id: "inst-1".to_string(),
            service_name: "test-svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8081,
            metadata: meta_v1,
            weight: 100,
            active_conns: Default::default(),
        });

        let inst_baseline = Arc::new(ServiceInstance {
            instance_id: "inst-0".to_string(),
            service_name: "test-svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: HashMap::new(),
            weight: 100,
            active_conns: Default::default(),
        });

        let mut instances = vec![inst_v1.clone(), inst_baseline.clone()];

        let (mut client, server) = tokio::io::duplex(1024);
        let stream: pingora::protocols::Stream = Box::new(server);
        let mut session = Session::new_h1(stream);

        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            client
                .write_all(b"GET /test HTTP/1.1\r\nHost: localhost\r\nx-version: v2\r\n\r\n")
                .await
                .unwrap();
        });
        session.read_request().await.unwrap();

        let mut ctx = GatewayCtx::default();

        plugin
            .upstream_peer_filter(&mut session, &mut instances, &mut ctx)
            .await
            .unwrap();

        // 应当降级回退保留基线节点，而非清空为 0 (BUG-1)
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].port, 8080);
    }
}
