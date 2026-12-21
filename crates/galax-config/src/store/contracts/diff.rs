use std::collections::HashMap;

use super::traits::{ChangeMask, DiscoveryDiff};
use galax_model::DiscoveryConfig;
use galax_model::DynamicConfig;

/// 对比两份 [`DynamicConfig`]，产出轻量 [`ChangeMask`] 位掩码与 [`DiscoveryDiff`]。
///
/// # 设计原理（Why）
/// 路由、插件、服务、静态站点、TLS、MCP 与发现源维度仅做结构判等并置位掩码，**零大对象克隆**；
/// 同时直接对比列表相等性（`prev.routes != new.routes`、`prev.global_plugins != new.global_plugins`），
/// 天然覆盖纯顺序调整与内容修改两类变更。
/// 仅对 `discovery_sources` 计算精确增删列表供控制面增删子发现客户端。
pub fn diff_configs(prev: &DynamicConfig, new: &DynamicConfig) -> (ChangeMask, DiscoveryDiff) {
    let mut mask = ChangeMask::EMPTY;

    if prev.mcp != new.mcp || prev.mcp_services != new.mcp_services {
        mask |= ChangeMask::MCP;
    }

    if prev.routes != new.routes {
        mask |= ChangeMask::ROUTES;
    }
    if prev.l4_routes != new.l4_routes {
        mask |= ChangeMask::L4;
    }
    if prev.grpc_transcode_services != new.grpc_transcode_services {
        mask |= ChangeMask::GRPC_TRANSCODE;
    }
    if prev.global_plugins != new.global_plugins {
        mask |= ChangeMask::GLOBAL_PLUGINS;
    }
    if prev.services != new.services {
        mask |= ChangeMask::SERVICES;
    }
    if prev.static_sites != new.static_sites {
        mask |= ChangeMask::STATIC_SITES;
    }
    if prev.certificates != new.certificates
        || prev.domains != new.domains
        || prev.acme_http_challenges != new.acme_http_challenges
    {
        mask |= ChangeMask::TLS;
    }
    let (discovery_mask, discovery) =
        diff_discovery_sources(&prev.discovery_sources, &new.discovery_sources);
    mask |= discovery_mask;

    (mask, discovery)
}

/// 仅对比发现源集合，产出发现变更掩码与精确增删列表。
///
/// 写路径声明 `ChangeMask::DISCOVERY` 时只需调用本函数计算发现源增量，
/// 避免对路由、插件、服务等大集合执行无谓的全量结构判等。
pub fn diff_discovery_sources(
    prev: &[DiscoveryConfig],
    new: &[DiscoveryConfig],
) -> (ChangeMask, DiscoveryDiff) {
    if prev == new {
        return (ChangeMask::EMPTY, DiscoveryDiff::default());
    }
    let mut mask = ChangeMask::DISCOVERY;
    let mut discovery = DiscoveryDiff::default();
    let has_empty_id = prev.iter().chain(new.iter()).any(|s| s.id().is_empty());
    if has_empty_id {
        mask |= ChangeMask::FULL_RELOAD;
        return (mask, discovery);
    }
    let prev_by_id: HashMap<&str, &DiscoveryConfig> = prev.iter().map(|s| (s.id(), s)).collect();
    let new_by_id: HashMap<&str, &DiscoveryConfig> = new.iter().map(|s| (s.id(), s)).collect();
    for src in new {
        match prev_by_id.get(src.id()) {
            Some(old) if *old == src => {}
            _ => discovery.upserted.push(src.clone()),
        }
    }
    for src in prev {
        if !new_by_id.contains_key(src.id()) {
            discovery.deleted.push(src.id().to_string());
        }
    }
    (mask, discovery)
}

/// 写路径已明确声明变更维度时的差异解析：跳过未声明维度的大集合比较。
///
/// 仅当声明包含 `DISCOVERY` 且未声明 `FULL_RELOAD` 时计算发现源增删明细；
/// `FULL_RELOAD` 由控制面执行发现源全量对账，无需逐条 diff。
pub fn diff_for_declared_mask(
    prev: &DynamicConfig,
    new: &DynamicConfig,
    declared: ChangeMask,
) -> (ChangeMask, DiscoveryDiff) {
    if declared.contains(ChangeMask::FULL_RELOAD) || !declared.contains(ChangeMask::DISCOVERY) {
        return (declared, DiscoveryDiff::default());
    }
    let (discovery_mask, discovery) =
        diff_discovery_sources(&prev.discovery_sources, &new.discovery_sources);
    (declared | discovery_mask, discovery)
}
