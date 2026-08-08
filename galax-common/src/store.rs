//! 配置仓库抽象:单 trait [`ConfigStore`] + 单通知通道 [`ConfigEvent`]。
//!
//! 替代旧的 `ConfigSource`(source.rs):读写粒度从「整份文档」演进为「单实体 CRUD」,
//! 写操作统一收敛到原子入口 [`ConfigStore::modify_all`](详见设计文档 §3.1),
//! 变更通知由全量 watch 通道演进为细粒度事件流 [`ConfigStore::subscribe`]。
//!
//! 详见 `docs/config_store_design.md`。

use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashMap;
use tokio::sync::broadcast;

use crate::config::{
    CertificateConfig, DomainConfig, DynamicConfig, McpServiceConfig, UserDefinition,
};
use crate::discovery::DiscoveryConfig;
use crate::plugin::PluginDefinition;
use crate::route::RouteDefinition;
use crate::service::ServiceConfig;

/// 对象安全的配置修改闭包。
///
/// [`ConfigStore`] 需支持 `Arc<dyn ConfigStore>` 对象分发,泛型方法不是 object-safe 的,
/// 因此修改闭包统一装箱。闭包返回 `Err` -> 本次写入整体放弃(任何后端都不落盘),
/// 可据此实现「存在即报错」的严格 create 等先检查后写入语义。
pub type ConfigModify<'a> = Box<dyn FnOnce(&mut DynamicConfig) -> Result<()> + Send + 'a>;

/// 对象安全的单路由原位修改闭包(路由级嵌套修改,如插件启停)。
pub type RouteModify<'a> = Box<dyn FnOnce(&mut RouteDefinition) -> Result<()> + Send + 'a>;

/// 细粒度配置变更事件。
///
/// 由各后端的监听/diff 逻辑或行级 CRUD 产出,经 [`ConfigStore::subscribe`] 广播。
/// 数据面第一阶段收到任何事件后 `load_config` + 全量重建;第二阶段按事件类型增量重建。
#[derive(Debug, Clone)]
pub enum ConfigEvent {
    /// 路由新增(id 之前不存在)
    RouteCreated(RouteDefinition),
    /// 路由更新(id 已存在,内容变更)
    RouteUpdated(RouteDefinition),
    /// 路由删除(携带被删路由 id)
    RouteDeleted(String),

    /// 全局插件新增或更新
    GlobalPluginUpserted(PluginDefinition),
    /// 全局插件删除
    GlobalPluginDeleted(String),

    /// 服务配置新增或更新
    ServiceUpserted(String, ServiceConfig),
    /// 服务配置删除
    ServiceDeleted(String),

    /// 证书新增或更新
    CertificateUpserted(CertificateConfig),
    /// 证书删除
    CertificateDeleted(String),

    /// 域名新增或更新
    DomainUpserted(DomainConfig),
    /// 域名删除
    DomainDeleted(String),

    /// MCP 服务新增或更新
    McpServiceUpserted(McpServiceConfig),
    /// MCP 服务删除
    McpServiceDeleted(String),

    /// 服务发现源新增或更新(静态/Nacos)
    DiscoverySourceUpserted(DiscoveryConfig),
    /// 服务发现源删除(携带被删源 id)
    DiscoverySourceDeleted(String),

    /// 用户新增或更新
    UserUpserted(UserDefinition),
    /// 用户删除(携带被删用户名)
    UserDeleted(String),

    /// 全量重载兜底(MCP 全局配置变更、全量写入、diff 基线不可用等)
    FullReload(DynamicConfig),
}

/// 配置仓库:唯一 trait、唯一通知通道、唯一写入口。
///
/// - 全量读:[`load_config`](Self::load_config);
/// - 原子写:[`modify_all`](Self::modify_all)(闭包在后端并发保护域内执行);
/// - 变更通知:[`subscribe`](Self::subscribe)(broadcast 事件流);
/// - 细粒度 CRUD:默认实现委托 `modify_all`,天然并发安全;
///   数据库后端可覆盖为行级实现以提升效率。
#[async_trait]
pub trait ConfigStore: Send + Sync {
    // ==================== 全量读 ====================

    /// 拉取最新的完整动态配置内容。
    async fn load_config(&self) -> Result<DynamicConfig>;

    // ==================== 原子写(唯一入口) ====================

    /// 在后端并发保护下执行原子的「读-改-校验-写」。
    ///
    /// 后端保证闭包在其保护域内执行:
    /// - File:全程持有写锁,load -> 闭包 -> validate -> 原子落盘;
    /// - Nacos:本地写锁横跨 get_config -> 闭包 -> validate -> publish_config;
    /// - MySQL:单事务 + config_meta 行锁(SELECT ... FOR UPDATE),事务内读全量 ->
    ///   闭包 -> 全量校验 -> 事务内写回 -> 版本自增 -> 提交。
    ///
    /// 闭包返回 `Ok` 且 `config.validate()` 通过才持久化;闭包返回 `Err` 则整体放弃,
    /// 什么都不写。校验只在后端实现内发生一次(闭包之后、落盘之前)。
    ///
    /// 这是唯一的全量写入口,所有默认 CRUD 实现均委托此方法。
    /// 只读后端可保留默认实现(直接 bail)。
    async fn modify_all(&self, _modify: ConfigModify<'_>) -> Result<()> {
        anyhow::bail!("当前配置源不支持写入操作")
    }

    // ==================== 变更通知(唯一通道) ====================

    /// 订阅配置变更事件流。必填方法,每个后端必须实现。本方法不推送当前状态。
    ///
    /// broadcast 通道:事件会投递给所有消费方;但通道缓冲有限(建议 64 批),
    /// 消费方落后过多时其未消费的早期事件会被覆盖,收到 `RecvError::Lagged(n)`——
    /// broadcast 并不保证单个消费方不丢事件,正确性由消费方契约
    /// 「Lagged -> load_config 全量恢复」兜底。
    ///
    /// **使用顺序:先调 `subscribe()` 持有接收端,再调 `load_config()` 获取初始配置。**
    /// 先订阅可保证区间内发生的变更事件一定进入通道(不丢);全量重建是幂等的,
    /// 重复收到事件无害。反序(先 load 后 subscribe)会永久丢失区间内的变更。
    async fn subscribe(&self) -> Result<broadcast::Receiver<Vec<ConfigEvent>>>;

    // ==================== 路由 CRUD ====================

    /// 新增或更新一条路由(按 `route.id` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.routes.iter_mut().find(|r| r.id == route.id) {
                *existing = route;
            } else {
                config.routes.push(route);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定 id 的路由。不存在时静默成功。
    async fn delete_route(&self, id: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.routes.retain(|r| r.id != id);
            Ok(())
        }))
        .await
    }

    /// 原位修改单条路由(路由插件启停等嵌套修改场景)。
    ///
    /// 闭包在后端保护域内执行(File:全程写锁;MySQL:行级 SELECT ... FOR UPDATE),
    /// 「读出路由 -> 修改 -> 校验 -> 落盘」全程原子,杜绝调用方在锁外读再 upsert
    /// 引入的丢失更新。路由不存在时不写入,返回 `Ok(false)`。
    /// 默认实现委托 `modify_all`(全量锁);数据库后端可覆盖为行级实现。
    async fn update_route_with(&self, id: &str, modify: RouteModify<'_>) -> Result<bool> {
        let mut found = false;
        self.modify_all(Box::new(|config| {
            if let Some(route) = config.routes.iter_mut().find(|r| r.id == id) {
                modify(route)?;
                found = true;
            }
            Ok(())
        }))
        .await?;
        Ok(found)
    }

    // ==================== 全局插件 CRUD ====================

    /// 新增或更新一个全局插件(按 `plugin.name` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_global_plugin(&self, plugin: PluginDefinition) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config
                .global_plugins
                .iter_mut()
                .find(|p| p.name == plugin.name)
            {
                *existing = plugin;
            } else {
                config.global_plugins.push(plugin);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定名称的全局插件。不存在时静默成功。
    async fn delete_global_plugin(&self, name: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.global_plugins.retain(|p| p.name != name);
            Ok(())
        }))
        .await
    }

    // ==================== 服务配置 CRUD ====================

    /// 新增或更新一个服务配置(按服务名去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_service(&self, name: String, service: ServiceConfig) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            is_new = !config.services.contains_key(&name);
            config.services.insert(name, service);
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定名称的服务配置。不存在时静默成功。
    async fn delete_service(&self, name: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.services.remove(name);
            Ok(())
        }))
        .await
    }

    // ==================== 证书 CRUD ====================

    /// 新增或更新一本证书(按 `cert.id` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_certificate(&self, cert: CertificateConfig) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.certificates.iter_mut().find(|c| c.id == cert.id) {
                *existing = cert;
            } else {
                config.certificates.push(cert);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定 id 的证书。不存在时静默成功。
    /// 注意:若仍有域名引用该证书,后端的全量 validate 会拒绝本次写入。
    async fn delete_certificate(&self, id: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.certificates.retain(|c| c.id != id);
            Ok(())
        }))
        .await
    }

    // ==================== 域名 CRUD ====================

    /// 新增或更新一个域名(按 `domain.host` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_domain(&self, domain: DomainConfig) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.domains.iter_mut().find(|d| d.host == domain.host) {
                *existing = domain;
            } else {
                config.domains.push(domain);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定 host 的域名。不存在时静默成功。
    async fn delete_domain(&self, host: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.domains.retain(|d| d.host != host);
            Ok(())
        }))
        .await
    }

    // ==================== MCP 服务 CRUD ====================

    /// 新增或更新一个 MCP 服务(按 `service.id` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_mcp_service(&self, service: McpServiceConfig) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config.mcp_services.iter_mut().find(|s| s.id == service.id) {
                *existing = service;
            } else {
                config.mcp_services.push(service);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定 id 的 MCP 服务。不存在时静默成功。
    async fn delete_mcp_service(&self, id: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.mcp_services.retain(|s| s.id != id);
            Ok(())
        }))
        .await
    }

    // ==================== 服务发现源 CRUD ====================

    /// 新增或更新一个服务发现源(按 `id` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_discovery_source(&self, source: DiscoveryConfig) -> Result<bool> {
        let mut is_new = false;
        let new_id = source.id().to_string();
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config
                .discovery_sources
                .iter_mut()
                .find(|s| s.id() == new_id.as_str())
            {
                *existing = source;
            } else {
                config.discovery_sources.push(source);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定 id 的服务发现源。不存在时静默成功。
    async fn delete_discovery_source(&self, id: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.discovery_sources.retain(|s| s.id() != id);
            Ok(())
        }))
        .await
    }

    // ==================== 用户 CRUD ====================

    /// 新增或更新一个用户(按 `username` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_user(&self, user: UserDefinition) -> Result<bool> {
        let mut is_new = false;
        self.modify_all(Box::new(|config| {
            if let Some(existing) = config
                .users
                .iter_mut()
                .find(|u| u.username == user.username)
            {
                *existing = user;
            } else {
                config.users.push(user);
                is_new = true;
            }
            Ok(())
        }))
        .await?;
        Ok(is_new)
    }

    /// 删除指定用户名的用户。不存在时静默成功。
    async fn delete_user(&self, username: &str) -> Result<()> {
        self.modify_all(Box::new(|config| {
            config.users.retain(|u| u.username != username);
            Ok(())
        }))
        .await
    }
}

/// 逐实体对比两份全量配置,产出细粒度变更事件。
///
/// 供 File / Nacos 后端的监听 diff 复用:
/// - 各实体按 key 匹配(路由/证书/MCP 服务按 id、插件按 name、域名按 host、服务按 map key);
/// - key 相同但内容变更 -> Updated/Upserted(依赖各实体的 `PartialEq`,
///   `RegexSpec` 以原始 pattern 字符串判等);
/// - MCP 全局配置(`mcp` 段,含 `mcp.plugins`)变更时无法细粒度表达,
///   清空细粒度事件退化为单个 [`ConfigEvent::FullReload`]。
pub fn diff_configs(prev: &DynamicConfig, new: &DynamicConfig) -> Vec<ConfigEvent> {
    // MCP 全局配置变更:退化为全量重载
    if prev.mcp != new.mcp {
        return vec![ConfigEvent::FullReload(new.clone())];
    }

    let mut events = Vec::new();

    // 各实体维度统一用「先建 key 索引再 diff」的 O(n+m) 做法:
    // 旧实现对每个实体在另一侧做 .iter().find() 线性查找,6 个维度全量 diff
    // 是 O(n·m)——文件 watcher 每次变更(含仅改一行的场景)都跑一遍,
    // 路由规模上千时每次热重载触发百万级比较。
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
    // 路由**列表序**变更(纯重排,内容不变):等 order 路由的匹配优先级以配置
    // 列表序为 tie-breaker(registry 稳定排序),重排静默改变匹配结果——旧实现
    // 按 id 匹配,重排不产生事件,数据面不重建。内容变更已触发重建时无需重复
    // 标记;纯重排补一条 RouteUpdated(事件载荷仅用于维度判定,消费方按变体
    // 重建路由树)。
    //
    // 排除条件必须同时覆盖 RouteDeleted:仅删除路由时 prev_order != new_order
    // (移除改变 id 列表)恒成立,若只排除 Updated/Created,纯删除会误报一条
    // 多余的 RouteUpdated——删除场景已被 RouteDeleted 覆盖,重建语义不变,
    // 事件流与日志出现与本意不符的「路由已更新」噪声。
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
            && let Some(first) = new.routes.first()
        {
            events.push(ConfigEvent::RouteUpdated(first.clone()));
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

    // 服务配置:按 map key 匹配(两侧本就是映射,直接 O(1) 查询)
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

    // 服务发现源:按 id 匹配。
    // 注意:直接编辑的配置文件里 id 可缺失(ensure_id 仅 CRUD 路径调用),
    // 空 id 源全部折叠为同一 key,按 id 的增删事件归属歧义。任一侧存在空 id
    // 且列表有变化时,整段退化为 FullReload,由消费方全量重读(数据面本就
    // 按事件重读全量,此退化只影响重建粒度,不影响正确性)。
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{HttpsMode, OpenapiConfig, OpenapiLocation};

    fn route(id: &str, uri: &str) -> RouteDefinition {
        RouteDefinition::new(id, uri)
    }

    fn service(lb_policy: &str) -> ServiceConfig {
        ServiceConfig {
            lb_policy: lb_policy.to_string(),
            protocol: Default::default(),
            tls: false,
            health_check: None,
            timeout: None,
        }
    }

    fn mcp_service(id: &str) -> McpServiceConfig {
        McpServiceConfig {
            id: id.to_string(),
            enabled: true,
            description: None,
            base_path: None,
            openapi: OpenapiConfig {
                source: OpenapiLocation::Local {
                    path: "/tmp/openapi.yaml".to_string(),
                },
                include: vec![],
                exclude: vec![],
            },
            upstream: None,
        }
    }

    fn disc_static(id: &str, svc: &str) -> DiscoveryConfig {
        DiscoveryConfig::Static {
            id: id.to_string(),
            services: std::collections::HashMap::from([(
                svc.to_string(),
                vec![crate::ServiceInstance {
                    instance_id: format!("{}#{}", svc, id),
                    service_name: svc.to_string(),
                    ip: "127.0.0.1".to_string(),
                    port: 8080,
                    metadata: std::collections::HashMap::new(),
                    weight: 100,
                    active_conns: Default::default(),
                }],
            )]),
        }
    }

    fn disc_nacos(id: &str, addr: &str) -> DiscoveryConfig {
        DiscoveryConfig::Nacos {
            id: id.to_string(),
            server_addr: addr.to_string(),
            namespace: None,
            group: None,
            username: None,
            password: None,
        }
    }

    #[test]
    fn test_diff_route_created_updated_deleted() {
        let prev = DynamicConfig {
            routes: vec![route("a", "lb://a"), route("b", "lb://b")],
            ..Default::default()
        };
        let mut new = prev.clone();
        new.routes[1].uri = "lb://b-v2".to_string(); // b 更新
        new.routes.push(route("c", "lb://c")); // c 新增
        new.routes.remove(0); // a 删除

        let events = diff_configs(&prev, &new);
        assert_eq!(events.len(), 3);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteUpdated(r) if r.id == "b"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteCreated(r) if r.id == "c"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteDeleted(id) if id == "a"))
        );
    }

    #[test]
    fn test_diff_unchanged_produces_no_events() {
        let cfg = DynamicConfig {
            routes: vec![route("a", "lb://a")],
            ..Default::default()
        };
        assert!(diff_configs(&cfg, &cfg.clone()).is_empty());
    }

    /// 回归:仅删除路由时不得误报 RouteUpdated(prev_order != new_order 由移除
    /// 引起,重排检测的排除条件必须覆盖 RouteDeleted)。
    #[test]
    fn test_diff_pure_deletion_no_spurious_route_updated() {
        let prev = DynamicConfig {
            routes: vec![route("a", "lb://a"), route("b", "lb://b")],
            ..Default::default()
        };
        let mut new = prev.clone();
        new.routes.remove(0); // 仅删除 a,无任何新增/更新/重排

        let events = diff_configs(&prev, &new);
        assert_eq!(events.len(), 1, "纯删除应只产出 RouteDeleted");
        assert!(
            matches!(&events[0], ConfigEvent::RouteDeleted(id) if id == "a"),
            "事件应为 RouteDeleted(a),实际: {:?}",
            events
        );
    }

    /// 纯重排(内容不变、仅交换顺序)仍必须产出 RouteUpdated,该分支语义不变。
    #[test]
    fn test_diff_pure_reorder_still_emits_route_updated() {
        let prev = DynamicConfig {
            routes: vec![route("a", "lb://a"), route("b", "lb://b")],
            ..Default::default()
        };
        let mut new = prev.clone();
        new.routes.reverse(); // 仅交换顺序

        let events = diff_configs(&prev, &new);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::RouteUpdated(_))),
            "纯重排必须产出 RouteUpdated,实际: {:?}",
            events
        );
    }

    #[test]
    fn test_diff_mcp_global_change_degrades_to_full_reload() {
        let prev = DynamicConfig::default();
        let mut new = DynamicConfig {
            routes: vec![route("a", "lb://a")],
            ..Default::default()
        };
        new.mcp.path_prefix = "/custom".to_string();

        // 即使同时有路由新增,也只产出一个 FullReload
        let events = diff_configs(&prev, &new);
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], ConfigEvent::FullReload(cfg) if cfg.mcp.path_prefix == "/custom" && cfg.routes.len() == 1)
        );
    }

    #[test]
    fn test_diff_services_domains_certs_mcp() {
        let prev = DynamicConfig {
            services: std::collections::BTreeMap::from([(
                "s1".to_string(),
                service("round_robin"),
            )]),
            domains: vec![DomainConfig {
                host: "a.com".to_string(),
                certificate_id: None,
                https_mode: HttpsMode::Off,
            }],
            certificates: vec![CertificateConfig {
                id: "c1".to_string(),
                cert: "/c.pem".to_string(),
                key: "/c.key".to_string(),
            }],
            mcp_services: vec![mcp_service("m1")],
            ..Default::default()
        };
        let mut new = prev.clone();
        new.services.get_mut("s1").unwrap().lb_policy = "random".to_string(); // 服务策略变更
        new.domains.clear(); // 域名删除
        new.certificates[0].cert = "/c2.pem".to_string(); // 证书内容变更
        new.mcp_services.clear(); // MCP 服务删除

        let events = diff_configs(&prev, &new);
        assert!(events
            .iter()
            .any(|e| matches!(e, ConfigEvent::ServiceUpserted(name, cfg) if name == "s1" && cfg.lb_policy == "random")));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::DomainDeleted(h) if h == "a.com"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::CertificateUpserted(c) if c.cert == "/c2.pem"))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ConfigEvent::McpServiceDeleted(id) if id == "m1"))
        );
    }

    #[test]
    fn test_diff_discovery_sources() {
        let prev = DynamicConfig {
            discovery_sources: vec![disc_static("s1", "a"), disc_nacos("n1", "x")],
            ..Default::default()
        };
        // s1 内容变更(更新)、n1 删除、n2 新增
        let new = DynamicConfig {
            discovery_sources: vec![disc_static("s1", "b"), disc_nacos("n2", "y")],
            ..Default::default()
        };
        let events = diff_configs(&prev, &new);
        assert_eq!(events.len(), 3);
        assert!(events.iter().any(|e| matches!(
            e,
            ConfigEvent::DiscoverySourceUpserted(d) if d.id() == "s1"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            ConfigEvent::DiscoverySourceUpserted(d) if d.id() == "n2"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            ConfigEvent::DiscoverySourceDeleted(id) if id == "n1"
        )));
    }
}
