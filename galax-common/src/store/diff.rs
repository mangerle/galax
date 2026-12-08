use std::collections::HashMap;
use std::hash::Hash;

use super::traits::ConfigEvent;
use crate::config::DynamicConfig;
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
    diff_by_key(
        &prev.global_plugins,
        &new.global_plugins,
        |p| p.name.as_str(),
        ConfigEvent::GlobalPluginUpserted,
        |p| ConfigEvent::GlobalPluginDeleted(p.name.clone()),
        &mut events,
    );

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
    diff_by_key(
        &prev.certificates,
        &new.certificates,
        |c| c.id.as_str(),
        ConfigEvent::CertificateUpserted,
        |c| ConfigEvent::CertificateDeleted(c.id.clone()),
        &mut events,
    );

    // 域名:按 host 匹配
    diff_by_key(
        &prev.domains,
        &new.domains,
        |d| d.host.as_str(),
        ConfigEvent::DomainUpserted,
        |d| ConfigEvent::DomainDeleted(d.host.clone()),
        &mut events,
    );

    // MCP 服务:按 id 匹配
    diff_by_key(
        &prev.mcp_services,
        &new.mcp_services,
        |s| s.id.as_str(),
        ConfigEvent::McpServiceUpserted,
        |s| ConfigEvent::McpServiceDeleted(s.id.clone()),
        &mut events,
    );

    // 服务发现源:按 id 匹配
    if prev.discovery_sources != new.discovery_sources
        && (prev.discovery_sources.iter().any(|s| s.id().is_empty())
            || new.discovery_sources.iter().any(|s| s.id().is_empty()))
    {
        return vec![ConfigEvent::FullReload(new.clone())];
    }
    diff_by_key(
        &prev.discovery_sources,
        &new.discovery_sources,
        |s| s.id(),
        ConfigEvent::DiscoverySourceUpserted,
        |s| ConfigEvent::DiscoverySourceDeleted(s.id().to_string()),
        &mut events,
    );

    // 用户:按 username 匹配（与登录/创建校验一致，执行 ASCII 大小写不敏感比较）
    diff_by_key(
        &prev.users,
        &new.users,
        |u| u.username.to_ascii_lowercase(),
        ConfigEvent::UserUpserted,
        |u| ConfigEvent::UserDeleted(u.username.clone()),
        &mut events,
    );

    events
}

/// 按键对新旧实体切片执行增量对比，分别生成新增/更新与删除事件。
fn diff_by_key<'a, T, K, FKey, FUpsert, FDelete>(
    prev: &'a [T],
    new: &'a [T],
    key_fn: FKey,
    upsert_ev: FUpsert,
    delete_ev: FDelete,
    events: &mut Vec<ConfigEvent>,
) where
    T: PartialEq + Clone,
    K: Eq + Hash,
    FKey: Fn(&'a T) -> K,
    FUpsert: Fn(T) -> ConfigEvent,
    FDelete: Fn(&T) -> ConfigEvent,
{
    let prev_map: HashMap<K, &T> = prev.iter().map(|item| (key_fn(item), item)).collect();
    let new_map: HashMap<K, &T> = new.iter().map(|item| (key_fn(item), item)).collect();
    for (k, item) in &new_map {
        match prev_map.get(k) {
            Some(old) if *old == *item => {}
            _ => events.push(upsert_ev((*item).clone())),
        }
    }
    for (k, old) in &prev_map {
        if !new_map.contains_key(k) {
            events.push(delete_ev(old));
        }
    }
}
