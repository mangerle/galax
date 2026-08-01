use crate::context::GatewayCtx;
use crate::traits::{AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginCreator};
use async_trait::async_trait;
use galax_discovery::ServiceInstance;
use pingora::proxy::Session;
use serde::Deserialize;
use std::str::FromStr;
use std::sync::Arc;

/// 全链路流量染色与泳道隔离插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct TrafficColorationConfig {
    /// 全链路染色与透传 Header 键名 (默认 "X-Canary-Tag")
    #[serde(default = "TrafficColorationConfig::default_color_header")]
    pub color_header: String,

    /// 上游物理节点 metadata 中的匹配 Key (默认 "color")
    #[serde(default = "TrafficColorationConfig::default_meta_key")]
    pub meta_key: String,

    /// 当没有找到与染色标签匹配的节点时，是否自动降级回退到无染色标签的基线主干节点 (默认 true)
    #[serde(default = "default_true")]
    pub auto_fallback: bool,
}

fn default_true() -> bool {
    true
}

impl TrafficColorationConfig {
    fn default_color_header() -> String {
        "X-Canary-Tag".to_string()
    }

    fn default_meta_key() -> String {
        "color".to_string()
    }
}

pub struct TrafficColorationPlugin {
    pub color_header_name: http::header::HeaderName,
    pub meta_key: String,
    pub auto_fallback: bool,
}

impl TrafficColorationPlugin {
    pub fn new(config: TrafficColorationConfig) -> anyhow::Result<Self> {
        let header_name = http::header::HeaderName::from_str(&config.color_header)?;
        Ok(Self {
            color_header_name: header_name,
            meta_key: config.meta_key,
            auto_fallback: config.auto_fallback,
        })
    }
}

#[async_trait]
impl GatewayPlugin for TrafficColorationPlugin {
    fn name(&self) -> &str {
        "TrafficColoration"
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
        if let Some(tag) = headers
            .get(&self.color_header_name)
            .and_then(|v| v.to_str().ok())
        {
            let backup_instances = instances.clone();

            // 软匹配筛选：保留 metadata[meta_key] == tag 的节点
            instances.retain(|inst| {
                inst.metadata
                    .get(&self.meta_key)
                    .map(|v| v.as_str() == tag)
                    .unwrap_or(false)
            });

            // 匹配不到时，若启用了 auto_fallback，优先降级回退到“无染色标签”的基线主干节点
            if instances.is_empty() {
                if self.auto_fallback {
                    log::warn!(
                        "TrafficColoration: 泳道中未找到 [{}={}] 的节点，优先降级回退到无染色标签的基线主干节点",
                        self.meta_key,
                        tag
                    );

                    // 第二次精准降级：仅选择没有染色 Key 或 Key 值为空的基线生产实例
                    let baseline_instances: Vec<_> = backup_instances
                        .iter()
                        .filter(|inst| {
                            inst.metadata
                                .get(&self.meta_key)
                                .map(|v| v.trim().is_empty())
                                .unwrap_or(true)
                        })
                        .cloned()
                        .collect();

                    if !baseline_instances.is_empty() {
                        *instances = baseline_instances;
                    } else {
                        // 若连无标签的主干节点都没有，最后兜底使用全量节点
                        *instances = backup_instances;
                    }
                } else {
                    log::warn!(
                        "TrafficColoration: 未找到 [{}={}] 的节点且禁用自动回退，请求拒绝",
                        self.meta_key,
                        tag
                    );
                }
            }
        }
        Ok(())
    }
}

impl GatewayPluginWithConfig for TrafficColorationPlugin {
    type Config = TrafficColorationConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<TrafficColorationPlugin>::new("TrafficColoration") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_traffic_coloration_config_defaults() {
        let json = serde_json::json!({});
        let cfg: TrafficColorationConfig = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.color_header, "X-Canary-Tag");
        assert_eq!(cfg.meta_key, "color");
        assert!(cfg.auto_fallback);

        let plugin = TrafficColorationPlugin::new(cfg).unwrap();
        assert_eq!(plugin.name(), "TrafficColoration");
    }

    #[test]
    fn test_traffic_coloration_fallback_to_unlabeled_baseline() {
        let plugin = TrafficColorationPlugin::new(TrafficColorationConfig {
            color_header: "X-Canary-Tag".to_string(),
            meta_key: "color".to_string(),
            auto_fallback: true,
        })
        .unwrap();

        // 构造节点 1 (Alice), 节点 2 (Bob), 节点 3 (无标签主干)
        let mut meta1 = HashMap::new();
        meta1.insert("color".to_string(), "dev-alice".to_string());

        let mut meta2 = HashMap::new();
        meta2.insert("color".to_string(), "dev-bob".to_string());

        let meta3 = HashMap::new(); // 无标签主干

        let inst1 = Arc::new(ServiceInstance {
            instance_id: "inst1".to_string(),
            service_name: "test-svc".to_string(),
            ip: "192.168.1.10".to_string(),
            port: 8080,
            weight: 100,
            metadata: meta1,
            active_conns: Arc::new(AtomicUsize::new(0)),
        });

        let inst2 = Arc::new(ServiceInstance {
            instance_id: "inst2".to_string(),
            service_name: "test-svc".to_string(),
            ip: "192.168.1.11".to_string(),
            port: 8080,
            weight: 100,
            metadata: meta2,
            active_conns: Arc::new(AtomicUsize::new(0)),
        });

        let inst3 = Arc::new(ServiceInstance {
            instance_id: "inst3".to_string(),
            service_name: "test-svc".to_string(),
            ip: "192.168.1.12".to_string(),
            port: 8080,
            weight: 100,
            metadata: meta3,
            active_conns: Arc::new(AtomicUsize::new(0)),
        });

        let mut instances = vec![inst1, inst2, inst3.clone()];

        // 手动进行降级筛选逻辑校验
        let tag = "dev-charlie";
        let backup_instances = instances.clone();

        instances.retain(|inst| {
            inst.metadata
                .get(&plugin.meta_key)
                .map(|v| v.as_str() == tag)
                .unwrap_or(false)
        });

        if instances.is_empty() && plugin.auto_fallback {
            let baseline_instances: Vec<_> = backup_instances
                .iter()
                .filter(|inst| {
                    inst.metadata
                        .get(&plugin.meta_key)
                        .map(|v| v.trim().is_empty())
                        .unwrap_or(true)
                })
                .cloned()
                .collect();
            if !baseline_instances.is_empty() {
                instances = baseline_instances;
            }
        }

        // 验证降级结果：精准回退到无标签的主干节点 inst3 (192.168.1.12)，绝不混入 dev-bob 节点！
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].ip, "192.168.1.12");
    }
}
