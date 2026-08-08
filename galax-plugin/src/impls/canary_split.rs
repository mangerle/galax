use crate::context::GatewayCtx;
use crate::traits::{AutoPluginCreator, GatewayPlugin, GatewayPluginWithConfig, PluginCreator};
use async_trait::async_trait;
use galax_discovery::ServiceInstance;
use pingora::proxy::Session;
use rand::Rng;
use serde::Deserialize;
use std::sync::Arc;

/// 金丝雀按比例切流插件配置。
#[derive(Debug, Clone, Deserialize)]
pub struct CanarySplitConfig {
    /// 上游物理节点 metadata 中的匹配 Key (默认 "version")
    #[serde(default = "CanarySplitConfig::default_meta_key")]
    pub meta_key: String,

    /// 灰度目标节点的元数据属性值 (如 "2.0.0" 或 "canary")
    pub meta_value: String,

    /// 切入灰度目标节点的概率百分比 (0.0 ~ 100.0)
    pub weight: f64,

    /// 当目标灰度节点全灭 (0 实例) 时，是否自动降级回退到老节点 (默认 true)
    #[serde(default = "default_true")]
    pub auto_fallback: bool,
}

fn default_true() -> bool {
    true
}

impl CanarySplitConfig {
    fn default_meta_key() -> String {
        "version".to_string()
    }
}

/// 金丝雀按比例流量切分插件。
///
/// 零 Header 依赖：纯粹在数据面基于节点元数据属性与概率分布完成流量划分；
/// 包含目标节点全灭降级保护与边界极值零开销短路。
pub struct CanarySplitPlugin {
    pub meta_key: String,
    pub meta_value: String,
    pub weight: f64,
    pub auto_fallback: bool,
}

impl CanarySplitPlugin {
    pub fn new(config: CanarySplitConfig) -> anyhow::Result<Self> {
        if !(0.0..=100.0).contains(&config.weight) {
            anyhow::bail!(
                "CanarySplit weight 必须在 [0.0, 100.0] 范围内，当前: {}",
                config.weight
            );
        }
        Ok(Self {
            meta_key: config.meta_key,
            meta_value: config.meta_value,
            weight: config.weight,
            auto_fallback: config.auto_fallback,
        })
    }
}

#[async_trait]
impl GatewayPlugin for CanarySplitPlugin {
    fn name(&self) -> &str {
        "CanarySplit"
    }

    fn has_upstream_peer_filter(&self) -> bool {
        true
    }

    async fn upstream_peer_filter(
        &self,
        _session: &mut Session,
        instances: &mut Vec<Arc<ServiceInstance>>,
        _ctx: &mut GatewayCtx,
    ) -> anyhow::Result<()> {
        self.split(instances);
        Ok(())
    }
}

impl CanarySplitPlugin {
    /// 切流筛选核心(与 Session 解耦,便于单测)。
    ///
    /// 零克隆实现:旧实现入口无条件 clone 整张实例表(O(N) Arc 克隆 ×2,
    /// 与 core 因 has_upstream_peer_filter 的克隆叠加),0%/100% 短路路径
    /// 也一样克隆。先无分配扫描目标/基线节点计数,按计数决定是否 retain:
    /// retain 是原地操作,回退路径(原列表未被修改时)直接返回,无需备份。
    fn split(&self, instances: &mut Vec<Arc<ServiceInstance>>) {
        if instances.is_empty() {
            return;
        }

        let mut target_count = 0usize;
        let mut baseline_count = 0usize;
        for inst in instances.iter() {
            match inst.metadata.get(&self.meta_key) {
                Some(v) if v.as_str() == self.meta_value => target_count += 1,
                _ => baseline_count += 1,
            }
        }

        // 边界极值短路(0% / 100%):零 retain、零克隆
        if self.weight <= 0.0 {
            // 0% 概率:保留主干老节点;全为目标节点时原列表不动(等价回退)
            if baseline_count > 0 {
                instances.retain(|inst| {
                    inst.metadata
                        .get(&self.meta_key)
                        .map(|v| v.as_str() != self.meta_value)
                        .unwrap_or(true)
                });
            }
            return;
        }

        if self.weight >= 100.0 {
            // 100% 概率:保留目标新节点;无目标节点时按 auto_fallback 处理
            if target_count > 0 {
                instances.retain(|inst| {
                    inst.metadata
                        .get(&self.meta_key)
                        .map(|v| v.as_str() == self.meta_value)
                        .unwrap_or(false)
                });
            } else if self.auto_fallback {
                log::warn!(
                    "CanarySplit: 100% 切流模式下未找到 [{}={}] 的目标节点，触发自动降级",
                    self.meta_key,
                    self.meta_value
                );
                // 原列表未修改,直接保留(等价回退到全量)
            } else {
                instances.clear();
            }
            return;
        }

        // 概率抽样判定 (0.0 .. 100.0)
        let rolled: f64 = rand::thread_rng().gen_range(0.0..100.0);

        if rolled < self.weight {
            // 命中权重概率：尝试分流给目标灰度新节点
            if target_count > 0 {
                instances.retain(|inst| {
                    inst.metadata
                        .get(&self.meta_key)
                        .map(|v| v.as_str() == self.meta_value)
                        .unwrap_or(false)
                });
            } else if self.auto_fallback {
                // 目标灰度节点全灭:优先降级回退到不带目标标签的基线主干节点
                log::warn!(
                    "CanarySplit: 命中 [{:.1}%] 切流但未找到 [{}={}] 的健康节点，优先降级回退到基线主干节点",
                    self.weight,
                    self.meta_key,
                    self.meta_value
                );
                if baseline_count > 0 {
                    instances.retain(|inst| {
                        inst.metadata
                            .get(&self.meta_key)
                            .map(|v| v.as_str() != self.meta_value)
                            .unwrap_or(true)
                    });
                }
                // baseline_count == 0(全为目标标签):原列表未修改,等价回退全量
            } else {
                log::warn!(
                    "CanarySplit: 未找到 [{}={}] 的目标节点且已禁用自动降级，请求将拒绝",
                    self.meta_key,
                    self.meta_value
                );
                instances.clear();
            }
        } else {
            // 未命中权重概率：分配给普通主干老节点
            if baseline_count > 0 {
                instances.retain(|inst| {
                    inst.metadata
                        .get(&self.meta_key)
                        .map(|v| v.as_str() != self.meta_value)
                        .unwrap_or(true)
                });
            }
            // baseline_count == 0(全为目标标签):原列表未修改,等价回退全量
        }
    }
}

impl GatewayPluginWithConfig for CanarySplitPlugin {
    type Config = CanarySplitConfig;

    fn create_with_config(config: Self::Config) -> anyhow::Result<Arc<dyn GatewayPlugin>> {
        Ok(Arc::new(Self::new(config)?))
    }
}

inventory::submit! {
    &AutoPluginCreator::<CanarySplitPlugin>::new("CanarySplit") as &'static dyn PluginCreator
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn test_canary_split_config_validation() {
        let json = serde_json::json!({
            "meta_key": "version",
            "meta_value": "2.0.0",
            "weight": 10.0
        });
        let cfg: CanarySplitConfig = serde_json::from_value(json).unwrap();
        let plugin = CanarySplitPlugin::new(cfg).unwrap();
        assert_eq!(plugin.name(), "CanarySplit");
        assert_eq!(plugin.weight, 10.0);

        // 校验非法权重
        let invalid_cfg = CanarySplitConfig {
            meta_key: "version".to_string(),
            meta_value: "2.0.0".to_string(),
            weight: 120.0,
            auto_fallback: true,
        };
        assert!(CanarySplitPlugin::new(invalid_cfg).is_err());
    }

    #[test]
    fn test_canary_split_zero_weight_short_circuit() {
        let plugin = CanarySplitPlugin::new(CanarySplitConfig {
            meta_key: "version".to_string(),
            meta_value: "2.0.0".to_string(),
            weight: 0.0,
            auto_fallback: true,
        })
        .unwrap();

        let mut meta1 = HashMap::new();
        meta1.insert("version".to_string(), "1.0.0".to_string());

        let mut meta2 = HashMap::new();
        meta2.insert("version".to_string(), "2.0.0".to_string());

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

        let mut instances = vec![inst1, inst2];
        let backup = instances.clone();

        // 直接测试 0% 极值筛选逻辑
        instances.retain(|inst| {
            inst.metadata
                .get(&plugin.meta_key)
                .map(|v| v.as_str() != plugin.meta_value)
                .unwrap_or(true)
        });
        if instances.is_empty() {
            instances = backup;
        }

        // 0% 概率短路保留 1.0.0 老节点
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].ip, "192.168.1.10");
    }

    /// 回归:零克隆重构后各分支语义与原实现等价——0% 保留基线、100% 无目标
    /// 降级回退、命中切流无目标降级基线、未命中保留基线。
    #[test]
    fn test_canary_split_split_semantics() {
        fn inst(id: &str, version: Option<&str>) -> Arc<ServiceInstance> {
            let metadata = match version {
                Some(v) => HashMap::from([("version".to_string(), v.to_string())]),
                None => HashMap::new(),
            };
            Arc::new(ServiceInstance {
                instance_id: id.to_string(),
                service_name: "s".to_string(),
                ip: format!("10.0.0.{}", id),
                port: 8080,
                weight: 100,
                metadata,
                active_conns: Arc::new(AtomicUsize::new(0)),
            })
        }
        let plugin = |weight: f64| {
            CanarySplitPlugin::new(CanarySplitConfig {
                meta_key: "version".to_string(),
                meta_value: "2.0.0".to_string(),
                weight,
                auto_fallback: true,
            })
            .unwrap()
        };

        // 0%:保留基线节点(1.0.0 与无标签)
        let mut pool = vec![inst("1", Some("1.0.0")), inst("2", Some("2.0.0"))];
        plugin(0.0).split(&mut pool);
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].instance_id, "1");

        // 0% 且全为目标标签:回退全量
        let mut pool = vec![inst("2", Some("2.0.0"))];
        plugin(0.0).split(&mut pool);
        assert_eq!(pool.len(), 1, "全目标标签时 0% 应回退全量");

        // 100% 且无目标节点:降级回退全量
        let mut pool = vec![inst("1", Some("1.0.0"))];
        plugin(100.0).split(&mut pool);
        assert_eq!(pool.len(), 1, "100% 无目标应降级回退");

        // 100% 且存在目标:保留目标
        let mut pool = vec![inst("1", Some("1.0.0")), inst("2", Some("2.0.0"))];
        plugin(100.0).split(&mut pool);
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].instance_id, "2");

        // 100% 无目标且禁用自动降级:拒绝(清空)
        let no_fallback = CanarySplitPlugin::new(CanarySplitConfig {
            meta_key: "version".to_string(),
            meta_value: "2.0.0".to_string(),
            weight: 100.0,
            auto_fallback: false,
        })
        .unwrap();
        let mut pool = vec![inst("1", Some("1.0.0"))];
        no_fallback.split(&mut pool);
        assert!(pool.is_empty(), "100% 无目标且禁用降级应清空");

        // 50%:无论命中与否,结果非空且只来自原池
        let mut pool = vec![inst("1", Some("1.0.0")), inst("2", Some("2.0.0"))];
        plugin(50.0).split(&mut pool);
        assert!(!pool.is_empty(), "50% 切流结果不得为空");
        assert!(
            pool.iter()
                .all(|i| i.instance_id == "1" || i.instance_id == "2"),
            "结果只应来自原池"
        );
    }

    #[test]
    fn test_canary_split_fallback_when_target_missing() {
        let plugin = CanarySplitPlugin::new(CanarySplitConfig {
            meta_key: "version".to_string(),
            meta_value: "2.0.0".to_string(),
            weight: 100.0,
            auto_fallback: true,
        })
        .unwrap();

        // 只有 1.0.0 老节点，缺失 2.0.0 目标节点
        let mut meta1 = HashMap::new();
        meta1.insert("version".to_string(), "1.0.0".to_string());

        let inst1 = Arc::new(ServiceInstance {
            instance_id: "inst1".to_string(),
            service_name: "test-svc".to_string(),
            ip: "192.168.1.10".to_string(),
            port: 8080,
            weight: 100,
            metadata: meta1,
            active_conns: Arc::new(AtomicUsize::new(0)),
        });

        let mut instances = vec![inst1];
        let backup = instances.clone();

        // 测试全灭降级
        instances.retain(|inst| {
            inst.metadata
                .get(&plugin.meta_key)
                .map(|v| v.as_str() == plugin.meta_value)
                .unwrap_or(false)
        });

        if instances.is_empty() && plugin.auto_fallback {
            instances = backup;
        }

        // 目标 2.0.0 节点全灭时，自动降级回退到仅有的 1.0.0 老节点
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].ip, "192.168.1.10");
    }
}
