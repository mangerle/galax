use std::collections::HashMap;

use super::traits::ConfigEvent;
use crate::config::{
    CertificateConfig, DomainConfig, DynamicConfig, McpServiceConfig, UserDefinition,
};
use crate::discovery::DiscoveryConfig;
use crate::plugin::PluginDefinition;
use crate::route::RouteDefinition;

/// 对比两份 [`DynamicConfig`],产出细粒度 [`ConfigEvent`] 列表。
///
/// 用于各后端(File watcher / Nacos 轮询 / MySQL 轮询)在检测到全量内容变更时,
/// 把全量变更转译为细粒度事件流,便于数据面做针对性局部重建。
///
/// 当 MCP 全局配置(`mcp`)发生变更、或任一侧存在空 id 发现源且列表有变时,退化为单条 [`ConfigEvent::FullReload`]。
pub fn diff_configs(prev: &DynamicConfig, new: &DynamicConfig) -> Vec<ConfigEvent> {
    let mut events = Vec::new();

    // MCP 全局配置(path_prefix / sse_endpoint_mode 等)变更:
    // 影响端点前缀与所有 MCP 路由,无法增量表达,直接产出 FullReload
    if prev.mcp != new.mcp {
        return vec![ConfigEvent::FullReload(new.clone())];
    }

    // 各实体维度统一用「先建 key 索引再 diff」的 O(n+m) 做法:
    let prev_route_by_id: HashMap<&str, &RouteDefinition> =
        prev.routes.iter().map(|r| (r.id.as_str(), r)).collect();
    let new_route_by_id: HashMap<&str, &RouteDefinition> =
        new.routes.iter().map(|r| (r.id.as_str(), r)).collect();

    // 路由:区分新增 / 更新 / 删除
    for (id, r) in &new_route_by_id {
        match prev_route_by_id.get(id) {
            Some(old) if old == r => {}
            Some(_) => events.push(ConfigEvent::RouteUpdated((**r).clone())),
            None => events.push(ConfigEvent::RouteCreated((**r).clone())),
        }
    }
    for id in prev_route_by_id.keys() {
        if !new_route_by_id.contains_key(id) {
            events.push(ConfigEvent::RouteDeleted((*id).to_string()));
        }
    }

    // 路由列表序变更
    {
        let prev_order: Vec<&str> = prev.routes.iter().map(|r| r.id.as_str()).collect();
        let new_order: Vec<&str> = new.routes.iter().map(|r| r.id.as_str()).collect();
        if prev_order != new_order
            && !events.iter().any(|e| {
                matches!(
                    e,
                    ConfigEvent::RouteUpdated(_)
                        | ConfigEvent::RouteCreated(_)
                        | ConfigEvent::RouteDeleted(_)
                )
            })
        {
            events.push(ConfigEvent::RouteOrderChanged(
                new.routes.iter().map(|r| r.id.clone()).collect(),
            ));
        }
    }

    // 全局插件:按 name 匹配
    let prev_plugin_by_name: HashMap<&str, &PluginDefinition> = prev
        .global_plugins
        .iter()
        .map(|p| (p.name.as_str(), p))
        .collect();
    let new_plugin_by_name: HashMap<&str, &PluginDefinition> = new
        .global_plugins
        .iter()
        .map(|p| (p.name.as_str(), p))
        .collect();
    for (name, p) in &new_plugin_by_name {
        match prev_plugin_by_name.get(name) {
            Some(old) if old == p => {}
            _ => events.push(ConfigEvent::GlobalPluginUpserted((**p).clone())),
        }
    }
    for name in prev_plugin_by_name.keys() {
        if !new_plugin_by_name.contains_key(name) {
            events.push(ConfigEvent::GlobalPluginDeleted((*name).to_string()));
        }
    }

    // 服务配置:按 map key 匹配
    for (name, cfg) in &new.services {
        match prev.services.get(name) {
            Some(old) if old == cfg => {}
            _ => events.push(ConfigEvent::ServiceUpserted(name.clone(), cfg.clone())),
        }
    }
    for name in prev.services.keys() {
        if !new.services.contains_key(name) {
            events.push(ConfigEvent::ServiceDeleted(name.clone()));
        }
    }

    // 证书:按 id 匹配
    let prev_cert_by_id: HashMap<&str, &CertificateConfig> = prev
        .certificates
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();
    let new_cert_by_id: HashMap<&str, &CertificateConfig> = new
        .certificates
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();
    for (id, c) in &new_cert_by_id {
        match prev_cert_by_id.get(id) {
            Some(old) if old == c => {}
            _ => events.push(ConfigEvent::CertificateUpserted((**c).clone())),
        }
    }
    for id in prev_cert_by_id.keys() {
        if !new_cert_by_id.contains_key(id) {
            events.push(ConfigEvent::CertificateDeleted((*id).to_string()));
        }
    }

    // 域名:按 host 匹配
    let prev_domain_by_host: HashMap<&str, &DomainConfig> =
        prev.domains.iter().map(|d| (d.host.as_str(), d)).collect();
    let new_domain_by_host: HashMap<&str, &DomainConfig> =
        new.domains.iter().map(|d| (d.host.as_str(), d)).collect();
    for (host, d) in &new_domain_by_host {
        match prev_domain_by_host.get(host) {
            Some(old) if old == d => {}
            _ => events.push(ConfigEvent::DomainUpserted((**d).clone())),
        }
    }
    for host in prev_domain_by_host.keys() {
        if !new_domain_by_host.contains_key(host) {
            events.push(ConfigEvent::DomainDeleted((*host).to_string()));
        }
    }

    // MCP 服务:按 id 匹配
    let prev_mcp_by_id: HashMap<&str, &McpServiceConfig> = prev
        .mcp_services
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    let new_mcp_by_id: HashMap<&str, &McpServiceConfig> = new
        .mcp_services
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    for (id, s) in &new_mcp_by_id {
        match prev_mcp_by_id.get(id) {
            Some(old) if old == s => {}
            _ => events.push(ConfigEvent::McpServiceUpserted((**s).clone())),
        }
    }
    for id in prev_mcp_by_id.keys() {
        if !new_mcp_by_id.contains_key(id) {
            events.push(ConfigEvent::McpServiceDeleted((*id).to_string()));
        }
    }

    // 服务发现源:按 id 匹配
    if prev.discovery_sources != new.discovery_sources
        && (prev.discovery_sources.iter().any(|s| s.id().is_empty())
            || new.discovery_sources.iter().any(|s| s.id().is_empty()))
    {
        return vec![ConfigEvent::FullReload(new.clone())];
    }
    let prev_disc_by_id: HashMap<&str, &DiscoveryConfig> =
        prev.discovery_sources.iter().map(|s| (s.id(), s)).collect();
    let new_disc_by_id: HashMap<&str, &DiscoveryConfig> =
        new.discovery_sources.iter().map(|s| (s.id(), s)).collect();
    for (id, s) in &new_disc_by_id {
        match prev_disc_by_id.get(id) {
            Some(old) if old == s => {}
            _ => events.push(ConfigEvent::DiscoverySourceUpserted((**s).clone())),
        }
    }
    for id in prev_disc_by_id.keys() {
        if !new_disc_by_id.contains_key(id) {
            events.push(ConfigEvent::DiscoverySourceDeleted((*id).to_string()));
        }
    }

    // 用户:按 username 匹配
    let prev_user_by_name: HashMap<&str, &UserDefinition> = prev
        .users
        .iter()
        .map(|u| (u.username.as_str(), u))
        .collect();
    let new_user_by_name: HashMap<&str, &UserDefinition> =
        new.users.iter().map(|u| (u.username.as_str(), u)).collect();
    for (name, u) in &new_user_by_name {
        match prev_user_by_name.get(name) {
            Some(old) if old == u => {}
            _ => events.push(ConfigEvent::UserUpserted((**u).clone())),
        }
    }
    for name in prev_user_by_name.keys() {
        if !new_user_by_name.contains_key(name) {
            events.push(ConfigEvent::UserDeleted((*name).to_string()));
        }
    }

    events
}
