use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::broadcast;

use super::traits::{ChangeMask, ConfigNotification, DiscoveryDiff};
use galax_model::DiscoveryConfig;
use galax_model::DynamicConfig;

/// 对配置文本计算轻量确定性指纹 `(字节长度, FNV-1a 64-bit)`。
///
/// # 设计原理（Why）
/// 本地写回与外部监听通过 16 字节指纹去重，避免在内存中常驻整份多 MB YAML/JSON 文本。
pub(crate) fn content_fingerprint(content: &str) -> (usize, u64) {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in content.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (content.len(), hash)
}

/// 后端将外部加载好的完整配置快照直接送交上层 [`CachedConfigStore`] 统一计算 diff。
///
/// 裸后端自身不保留 `prev` 基线也不调用 `diff_configs`，彻底消除双重 diff 与多份基线拷贝。
pub(crate) fn notify_external_snapshot(
    tx: &broadcast::Sender<ConfigNotification>,
    seq: &AtomicU64,
    config: Arc<DynamicConfig>,
) {
    let local_revision = seq.fetch_add(1, Ordering::AcqRel).saturating_add(1);
    let _ = tx.send(ConfigNotification {
        local_revision,
        config,
        mask: ChangeMask::FULL_RELOAD,
        discovery: DiscoveryDiff::default(),
    });
}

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
