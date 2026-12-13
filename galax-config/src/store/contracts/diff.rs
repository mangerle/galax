use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::broadcast;

use super::traits::{ChangeMask, ConfigNotification, DiscoveryDiff};
use galax_model::DiscoveryConfig;
use galax_model::DynamicConfig;

/// 对比两份 [`DynamicConfig`]，产出轻量 [`ChangeMask`] 位掩码与 [`DiscoveryDiff`]。
///
/// # 设计原理（Why）
/// 路由、插件、服务、TLS、MCP 与用户维度仅做结构判等并置位掩码，**零大对象克隆**；
/// 同时直接对比列表相等性（`prev.routes != new.routes`、`prev.global_plugins != new.global_plugins`），
/// 天然覆盖纯顺序调整与内容修改两类变更。
/// 仅对 `discovery_sources` 计算精确增删列表供控制面增删子发现客户端。
pub fn diff_configs(prev: &DynamicConfig, new: &DynamicConfig) -> (ChangeMask, DiscoveryDiff) {
    let mut mask = ChangeMask::EMPTY;
    let mut discovery = DiscoveryDiff::default();

    if prev.mcp != new.mcp || prev.mcp_services != new.mcp_services {
        mask |= ChangeMask::MCP;
    }

    if prev.routes != new.routes {
        mask |= ChangeMask::ROUTES;
    }
    if prev.global_plugins != new.global_plugins {
        mask |= ChangeMask::GLOBAL_PLUGINS;
    }
    if prev.services != new.services {
        mask |= ChangeMask::SERVICES;
    }
    if prev.certificates != new.certificates || prev.domains != new.domains {
        mask |= ChangeMask::TLS;
    }
    if prev.admin().users != new.admin().users {
        mask |= ChangeMask::USERS;
    }

    if prev.discovery_sources != new.discovery_sources {
        mask |= ChangeMask::DISCOVERY;
        let has_empty_id = prev
            .discovery_sources
            .iter()
            .chain(new.discovery_sources.iter())
            .any(|s| s.id().is_empty());
        if has_empty_id {
            mask |= ChangeMask::FULL_RELOAD;
        } else {
            let prev_by_id: HashMap<&str, &DiscoveryConfig> =
                prev.discovery_sources.iter().map(|s| (s.id(), s)).collect();
            let new_by_id: HashMap<&str, &DiscoveryConfig> =
                new.discovery_sources.iter().map(|s| (s.id(), s)).collect();

            for src in &new.discovery_sources {
                match prev_by_id.get(src.id()) {
                    Some(old) if *old == src => {}
                    _ => discovery.upserted.push(src.clone()),
                }
            }
            for src in &prev.discovery_sources {
                if !new_by_id.contains_key(src.id()) {
                    discovery.deleted.push(src.id().to_string());
                }
            }
        }
    }

    (mask, discovery)
}

/// 配置变更差异计算与广播发布器。
///
/// 统一收口 File / MySQL / Nacos 三个持久化后端共用的基线维护、差异计算、
/// 本地修订号递增与事件广播状态机，避免三后端各自维护一套重复逻辑。
pub(crate) struct ConfigDiffPublisher {
    event_tx: broadcast::Sender<ConfigNotification>,
    prev: Option<Arc<DynamicConfig>>,
    sequence: u64,
}

impl ConfigDiffPublisher {
    pub(crate) fn new(
        event_tx: broadcast::Sender<ConfigNotification>,
        initial_prev: Option<Arc<DynamicConfig>>,
    ) -> Self {
        Self {
            event_tx,
            prev: initial_prev,
            sequence: 0,
        }
    }

    /// 若尚未建立基线则写入初始基线（供首次加载播种，避免首次推送退化为全量）。
    pub(crate) fn seed_if_empty(&mut self, config: Arc<DynamicConfig>) {
        if self.prev.is_none() {
            self.prev = Some(config);
        }
    }

    /// 对比新配置与上次基线；若有维度变化则自增本地修订号并广播，发送成功时推进基线。
    pub(crate) fn publish(&mut self, new_config: Arc<DynamicConfig>) {
        let next_rev = self.sequence.saturating_add(1);
        if self.publish_with_revision(new_config, next_rev) {
            self.sequence = next_rev;
        }
    }

    /// 使用外部指定的修订号对比并广播配置变更；返回是否实际尝试了广播。
    pub(crate) fn publish_with_revision(
        &mut self,
        new_config: Arc<DynamicConfig>,
        local_revision: u64,
    ) -> bool {
        let (mask, discovery) = match self.prev.as_ref() {
            Some(prev) => diff_configs(prev, &new_config),
            None => (ChangeMask::FULL_RELOAD, DiscoveryDiff::default()),
        };
        if mask.is_empty() {
            self.prev = Some(new_config);
            return false;
        }
        let sent = self
            .event_tx
            .send(ConfigNotification {
                local_revision,
                config: new_config.clone(),
                mask,
                discovery,
            })
            .is_ok();
        if sent {
            self.prev = Some(new_config);
        }
        true
    }
}
