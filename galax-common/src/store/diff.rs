use std::collections::HashMap;

use super::traits::{ChangeMask, DiscoveryDiff};
use crate::config::DynamicConfig;
use crate::discovery::DiscoveryConfig;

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

    if prev.mcp != new.mcp {
        mask |= ChangeMask::FULL_RELOAD | ChangeMask::MCP;
    } else if prev.mcp_services != new.mcp_services {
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
    if prev.users != new.users {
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
