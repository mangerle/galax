use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::broadcast;

use super::error::StoreError;
use crate::config::{
    CertificateConfig, DomainConfig, DynamicConfig, McpServiceConfig, UserDefinition,
};
use crate::discovery::DiscoveryConfig;
use crate::plugin::PluginDefinition;
use crate::route::RouteDefinition;
use crate::service::ServiceConfig;

/// 配置变更推送包：将消费方所需的新快照与增量事件列表原子绑定。
///
/// 消除消费方收到事件后再回拉 `load_config()` 造成的双重 IO/解析开销，
/// 并彻底杜绝 `events_T1` 与 `config_T2` 错位导致的 TOCTOU 状态撕裂。
#[derive(Debug, Clone)]
pub struct ConfigNotification {
    /// 与本批事件严格对应的新版完整动态配置快照
    pub config: Arc<DynamicConfig>,
    /// 由基线 diff 产出的细粒度变更事件列表
    pub events: Vec<ConfigEvent>,
}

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
    /// 路由列表顺序变更(包含按新顺序排列的路由 id 列表)
    RouteOrderChanged(Vec<String>),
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

    /// 订阅配置变更通知流。必填方法,每个后端必须实现。本方法不推送当前状态。
    ///
    /// broadcast 通道:通知会投递给所有消费方;但通道缓冲有限(建议 64 批),
    /// 消费方落后过多时其未消费的早期通知会被覆盖,收到 `RecvError::Lagged(n)`——
    /// 正确性由消费方契约「Lagged -> load_config 全量恢复」兜底。
    ///
    /// **使用顺序:先调 `subscribe()` 持有接收端,再调 `load_config()` 获取初始配置。**
    /// 先订阅可保证区间内发生的变更通知一定进入通道(不丢);全量重建是幂等的,
    /// 重复收到通知无害。反序(先 load 后 subscribe)会永久丢失区间内的变更。
    async fn subscribe(&self) -> Result<broadcast::Receiver<ConfigNotification>>;

    /// 通知配置仓库停止后台监听或轮询任务，实现与网关全局停机信号的统一优雅退场。
    fn shutdown(&self) {}

    // ==================== 路由 CRUD ====================

    /// 严格新建路由:若 `route.id` 已存在则返回 [`StoreError::Conflict`]。
    async fn create_route(&self, route: RouteDefinition) -> Result<()> {
        self.modify_all(Box::new(move |config| {
            if config.routes.iter().any(|r| r.id == route.id) {
                anyhow::bail!(StoreError::Conflict(format!(
                    "路由名称 [{}] 已存在",
                    route.id
                )));
            }
            config.routes.push(route);
            Ok(())
        }))
        .await
    }

    /// 严格删除指定 id 的路由:不存在时返回 [`StoreError::NotFound`]。
    async fn delete_route_strict(&self, id: &str) -> Result<()> {
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            let before = config.routes.len();
            config.routes.retain(|r| r.id != id_owned);
            if config.routes.len() == before {
                anyhow::bail!(StoreError::NotFound(format!(
                    "未找到要删除的路由: {}",
                    id_owned
                )));
            }
            Ok(())
        }))
        .await
    }

    /// 新增或更新一条路由(按 `route.id` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_route(&self, route: RouteDefinition) -> Result<bool> {
        let is_new = Arc::new(AtomicBool::new(false));
        let is_new_clone = is_new.clone();
        self.modify_all(Box::new(move |config| {
            if let Some(existing) = config.routes.iter_mut().find(|r| r.id == route.id) {
                *existing = route;
            } else {
                config.routes.push(route);
                is_new_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(is_new.load(Ordering::Relaxed))
    }

    /// 删除指定 id 的路由。不存在时静默成功。
    async fn delete_route(&self, id: &str) -> Result<()> {
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            config.routes.retain(|r| r.id != id_owned);
            Ok(())
        }))
        .await
    }

    /// 原位修改单条路由(供插件启停等路由级细粒度操作复用)。
    /// 存在时原位修改并返回 `Ok(true)`；路由不存在时返回 `Ok(false)` 且不写入。
    async fn update_route_with(&self, id: &str, modify: RouteModify<'_>) -> Result<bool> {
        let found = Arc::new(AtomicBool::new(false));
        let found_clone = found.clone();
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            if let Some(route) = config.routes.iter_mut().find(|r| r.id == id_owned) {
                modify(route)?;
                found_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(found.load(Ordering::Relaxed))
    }

    // ==================== 全局插件 CRUD ====================

    /// 新增或更新全局插件(按 `plugin.name` 去重)。
    async fn upsert_global_plugin(&self, plugin: PluginDefinition) -> Result<bool> {
        let is_new = Arc::new(AtomicBool::new(false));
        let is_new_clone = is_new.clone();
        self.modify_all(Box::new(move |config| {
            if let Some(existing) = config
                .global_plugins
                .iter_mut()
                .find(|p| p.name == plugin.name)
            {
                *existing = plugin;
            } else {
                config.global_plugins.push(plugin);
                is_new_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(is_new.load(Ordering::Relaxed))
    }

    /// 删除指定名称的全局插件。不存在时静默成功。
    async fn delete_global_plugin(&self, name: &str) -> Result<()> {
        let name_owned = name.to_string();
        self.modify_all(Box::new(move |config| {
            config.global_plugins.retain(|p| p.name != name_owned);
            Ok(())
        }))
        .await
    }

    // ==================== 服务配置 CRUD ====================

    /// 新增或更新服务配置。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_service(&self, name: String, service: ServiceConfig) -> Result<bool> {
        let is_new = Arc::new(AtomicBool::new(false));
        let is_new_clone = is_new.clone();
        self.modify_all(Box::new(move |config| {
            if config.services.insert(name, service).is_none() {
                is_new_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(is_new.load(Ordering::Relaxed))
    }

    /// 删除服务配置。不存在时静默成功。
    async fn delete_service(&self, name: &str) -> Result<()> {
        let name_owned = name.to_string();
        self.modify_all(Box::new(move |config| {
            config.services.remove(&name_owned);
            Ok(())
        }))
        .await
    }

    // ==================== 证书 CRUD ====================

    /// 新增或更新证书(按 `certificate.id` 去重)。
    async fn upsert_certificate(&self, certificate: CertificateConfig) -> Result<bool> {
        let is_new = Arc::new(AtomicBool::new(false));
        let is_new_clone = is_new.clone();
        self.modify_all(Box::new(move |config| {
            if let Some(existing) = config
                .certificates
                .iter_mut()
                .find(|c| c.id == certificate.id)
            {
                *existing = certificate;
            } else {
                config.certificates.push(certificate);
                is_new_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(is_new.load(Ordering::Relaxed))
    }

    /// 严格删除指定 id 的证书:若仍有域名引用该证书则返回 [`StoreError::Conflict`]。
    async fn delete_certificate_strict(&self, id: &str) -> Result<()> {
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            if config
                .domains
                .iter()
                .any(|d| d.certificate_id.as_ref() == Some(&id_owned))
            {
                anyhow::bail!(StoreError::Conflict(
                    "无法删除此证书：当前仍有域名与其绑定，请先修改域名的证书关联".to_string()
                ));
            }
            config.certificates.retain(|c| c.id != id_owned);
            Ok(())
        }))
        .await
    }

    /// 删除指定 id 的证书。不存在时静默成功。
    async fn delete_certificate(&self, id: &str) -> Result<()> {
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            config.certificates.retain(|c| c.id != id_owned);
            Ok(())
        }))
        .await
    }

    // ==================== 域名 CRUD ====================

    /// 新增或更新域名(按 `domain.host` 去重，并原子校验关联证书存在性)。
    async fn upsert_domain(&self, domain: DomainConfig) -> Result<bool> {
        let is_new = Arc::new(AtomicBool::new(false));
        let is_new_clone = is_new.clone();
        self.modify_all(Box::new(move |config| {
            if let Some(cert_id) = &domain.certificate_id {
                if !config.certificates.iter().any(|c| &c.id == cert_id) {
                    anyhow::bail!(StoreError::Validation(format!(
                        "关联证书 [{}] 不存在",
                        cert_id
                    )));
                }
            }
            if let Some(existing) = config.domains.iter_mut().find(|d| d.host == domain.host) {
                *existing = domain;
            } else {
                config.domains.push(domain);
                is_new_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(is_new.load(Ordering::Relaxed))
    }

    /// 删除指定 host 的域名。不存在时静默成功。
    async fn delete_domain(&self, host: &str) -> Result<()> {
        let host_owned = host.to_string();
        self.modify_all(Box::new(move |config| {
            config.domains.retain(|d| d.host != host_owned);
            Ok(())
        }))
        .await
    }

    // ==================== MCP 服务 CRUD ====================

    /// 严格新建 MCP 服务:以锁内 `path_prefix` 校验语义并在 ID 冲突时返回 [`StoreError::Conflict`]。
    async fn create_mcp_service(&self, mcp_service: McpServiceConfig) -> Result<()> {
        self.modify_all(Box::new(move |config| {
            crate::config::validate_mcp_entity(&mcp_service, &config.mcp.path_prefix)
                .map_err(|e| StoreError::Validation(e.to_string()))?;
            if config.mcp_services.iter().any(|s| s.id == mcp_service.id) {
                anyhow::bail!(StoreError::Conflict(format!(
                    "MCP 服务 ID [{}] 已存在",
                    mcp_service.id
                )));
            }
            config.mcp_services.push(mcp_service);
            Ok(())
        }))
        .await
    }

    /// 严格删除指定 id 的 MCP 服务:不存在时返回 [`StoreError::NotFound`]。
    async fn delete_mcp_service_strict(&self, id: &str) -> Result<()> {
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            let before = config.mcp_services.len();
            config.mcp_services.retain(|s| s.id != id_owned);
            if config.mcp_services.len() == before {
                anyhow::bail!(StoreError::NotFound(format!(
                    "未找到要删除的 MCP 服务: {}",
                    id_owned
                )));
            }
            Ok(())
        }))
        .await
    }

    /// 新增或更新 MCP 服务(按 `mcp_service.id` 去重)。
    async fn upsert_mcp_service(&self, mcp_service: McpServiceConfig) -> Result<bool> {
        let is_new = Arc::new(AtomicBool::new(false));
        let is_new_clone = is_new.clone();
        self.modify_all(Box::new(move |config| {
            if let Some(existing) = config
                .mcp_services
                .iter_mut()
                .find(|s| s.id == mcp_service.id)
            {
                *existing = mcp_service;
            } else {
                config.mcp_services.push(mcp_service);
                is_new_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(is_new.load(Ordering::Relaxed))
    }

    /// 删除指定 id 的 MCP 服务。不存在时静默成功。
    async fn delete_mcp_service(&self, id: &str) -> Result<()> {
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            config.mcp_services.retain(|s| s.id != id_owned);
            Ok(())
        }))
        .await
    }

    // ==================== 服务发现源 CRUD ====================

    /// 严格新建服务发现源:ID 已存在时返回 [`StoreError::Conflict`]。
    async fn create_discovery_source(&self, source: DiscoveryConfig) -> Result<()> {
        self.modify_all(Box::new(move |config| {
            if config
                .discovery_sources
                .iter()
                .any(|s| s.id() == source.id())
            {
                anyhow::bail!(StoreError::Conflict(format!(
                    "发现源 ID [{}] 已存在",
                    source.id()
                )));
            }
            config.discovery_sources.push(source);
            Ok(())
        }))
        .await
    }

    /// 严格删除指定 id 的服务发现源:不存在时返回 [`StoreError::NotFound`]。
    async fn delete_discovery_source_strict(&self, id: &str) -> Result<()> {
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            let before = config.discovery_sources.len();
            config
                .discovery_sources
                .retain(|s| s.id() != id_owned.as_str());
            if config.discovery_sources.len() == before {
                anyhow::bail!(StoreError::NotFound(format!(
                    "未找到要删除的发现源: {}",
                    id_owned
                )));
            }
            Ok(())
        }))
        .await
    }

    /// 新增或更新服务发现源(按 `source.id()` 去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_discovery_source(&self, source: DiscoveryConfig) -> Result<bool> {
        let is_new = Arc::new(AtomicBool::new(false));
        let is_new_clone = is_new.clone();
        self.modify_all(Box::new(move |config| {
            let src_id = source.id().to_string();
            if let Some(existing) = config
                .discovery_sources
                .iter_mut()
                .find(|s| s.id() == src_id)
            {
                *existing = source;
            } else {
                config.discovery_sources.push(source);
                is_new_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(is_new.load(Ordering::Relaxed))
    }

    /// 删除指定 id 的服务发现源。不存在时静默成功。
    async fn delete_discovery_source(&self, id: &str) -> Result<()> {
        let id_owned = id.to_string();
        self.modify_all(Box::new(move |config| {
            config.discovery_sources.retain(|s| s.id() != id_owned);
            Ok(())
        }))
        .await
    }

    // ==================== 用户 CRUD ====================

    /// 新增或更新用户(按 `user.username` 不区分大小写去重)。
    /// 返回 `Ok(true)` 表示新增,`Ok(false)` 表示更新。
    async fn upsert_user(&self, user: UserDefinition) -> Result<bool> {
        let is_new = Arc::new(AtomicBool::new(false));
        let is_new_clone = is_new.clone();
        self.modify_all(Box::new(move |config| {
            if let Some(existing) = config
                .users
                .iter_mut()
                .find(|u| u.username.eq_ignore_ascii_case(&user.username))
            {
                *existing = user;
            } else {
                config.users.push(user);
                is_new_clone.store(true, Ordering::Relaxed);
            }
            Ok(())
        }))
        .await?;
        Ok(is_new.load(Ordering::Relaxed))
    }

    /// 删除指定 username 的用户(不区分大小写匹配)。不存在时静默成功。
    async fn delete_user(&self, username: &str) -> Result<()> {
        let name_owned = username.to_string();
        self.modify_all(Box::new(move |config| {
            config
                .users
                .retain(|u| !u.username.eq_ignore_ascii_case(&name_owned));
            Ok(())
        }))
        .await
    }
}
