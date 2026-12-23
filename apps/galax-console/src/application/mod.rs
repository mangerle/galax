//! 控制台应用服务层。
//!
//! 统一承载路由、域名、插件、服务、发现源、MCP、证书与用户的配置读写、业务校验与脱敏逻辑，
//! HTTP handler 层仅负责请求解析、鉴权上下文与状态码映射。

use std::sync::Arc;

use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, ConfigView, StoreError};
use galax_model::DynamicConfig;

mod audit;
mod auth;
mod discovery;
mod domain;
mod grpc_transcode;
mod mcp;
mod node;
mod plugin;
mod route;
pub(crate) mod security;
mod service;
mod static_site;
mod tls;
mod user;

pub(crate) use audit::{
    AuditApplication, AuditLogEntry, AuditLogFilter, AuditStatusFilter, NewAuditLog,
};
pub(crate) use auth::AuthApplication;
pub(crate) use discovery::{DiscoveryApplication, DiscoverySourceSummary};
pub(crate) use domain::DomainApplication;
pub(crate) use grpc_transcode::{GrpcReflectResult, GrpcTranscodeApplication};
pub(crate) use mcp::McpApplication;
pub(crate) use node::{ClusterNodesOverview, NodeApplication, NodeRecord};
pub(crate) use plugin::PluginApplication;
pub(crate) use route::RouteApplication;
pub(crate) use service::ServiceApplication;
pub(crate) use static_site::StaticSiteApplication;
pub(crate) use tls::{
    AcmeIssueRequest, AcmeIssueResult, CertificateApplication, CertificateRenewalStatus,
    CertificateSummary,
};
pub(crate) use user::UserApplication;

/// 读取配置仓库维护的权威共享快照（零拷贝）。
///
/// 参数仅要求只读 [`ConfigView`]，控制台读路径无需感知写入与生命周期能力。
pub(crate) fn load_config_snapshot(view: &dyn ConfigView) -> Arc<DynamicConfig> {
    view.snapshot()
}

/// 针对 `DynamicConfig` 内某个 `Vec<T>` 集合的通用原子 CRUD 辅助句柄。
///
/// 收口重复的 `modify_all` 判重、替换、严格删除与幂等删除样板，保持单次原子提交语义。
pub(crate) struct VecStore<'a, T, FList, FId> {
    store: &'a Arc<dyn ConfigRuntime>,
    mask: ChangeMask,
    select_vec: FList,
    id_of: FId,
    _marker: std::marker::PhantomData<fn() -> T>,
}

/// 构造 `DynamicConfig` 集合 CRUD 辅助句柄。
pub(crate) fn vec_store<T, FList, FId>(
    store: &Arc<dyn ConfigRuntime>,
    mask: ChangeMask,
    select_vec: FList,
    id_of: FId,
) -> VecStore<'_, T, FList, FId>
where
    T: Send + 'static,
    FList: Fn(&mut DynamicConfig) -> &mut Vec<T> + Send + 'static,
    FId: Fn(&T) -> &str + Send + 'static,
{
    VecStore {
        store,
        mask,
        select_vec,
        id_of,
        _marker: std::marker::PhantomData,
    }
}

impl<T, FList, FId> VecStore<'_, T, FList, FId>
where
    T: Send + 'static,
    FList: Fn(&mut DynamicConfig) -> &mut Vec<T> + Send + 'static,
    FId: Fn(&T) -> &str + Send + 'static,
{
    /// 新增唯一元素，若相同 ID 已存在则返回 `StoreError::Conflict`。
    pub(crate) async fn create(self, item: T, conflict_prefix: &str) -> ConfigStoreResult<()> {
        let Self {
            store,
            mask,
            select_vec,
            id_of,
            ..
        } = self;
        let prefix = conflict_prefix.to_string();
        store
            .modify_all_with_mask(
                mask,
                Box::new(move |config| {
                    let items = select_vec(config);
                    let new_id = id_of(&item);
                    if items.iter().any(|existing| id_of(existing) == new_id) {
                        return Err(
                            StoreError::Conflict(format!("{prefix} [{new_id}] 已存在")).into()
                        );
                    }
                    items.push(item);
                    Ok(())
                }),
            )
            .await
    }

    /// 按 ID 原地更新或追加元素（幂等 upsert）。
    pub(crate) async fn upsert(self, item: T) -> ConfigStoreResult<()> {
        let Self {
            store,
            mask,
            select_vec,
            id_of,
            ..
        } = self;
        store
            .modify_all_with_mask(
                mask,
                Box::new(move |config| {
                    let items = select_vec(config);
                    let new_id = id_of(&item);
                    if let Some(existing) =
                        items.iter_mut().find(|existing| id_of(existing) == new_id)
                    {
                        *existing = item;
                    } else {
                        items.push(item);
                    }
                    Ok(())
                }),
            )
            .await
    }

    /// 严格按 ID 删除单个元素，未命中时返回 `StoreError::NotFound`。
    pub(crate) async fn delete_strict(
        self,
        id: &str,
        not_found_prefix: &str,
    ) -> ConfigStoreResult<()> {
        let Self {
            store,
            mask,
            select_vec,
            id_of,
            ..
        } = self;
        let target_id = id.to_string();
        let prefix = not_found_prefix.to_string();
        store
            .modify_all_with_mask(
                mask,
                Box::new(move |config| {
                    let items = select_vec(config);
                    let before = items.len();
                    items.retain(|item| id_of(item) != target_id);
                    if items.len() == before {
                        return Err(StoreError::NotFound(format!("{prefix}: {target_id}")).into());
                    }
                    Ok(())
                }),
            )
            .await
    }

    /// 幂等按 ID 删除元素，未命中时不报错。
    pub(crate) async fn delete_idempotent(self, id: &str) -> ConfigStoreResult<()> {
        let Self {
            store,
            mask,
            select_vec,
            id_of,
            ..
        } = self;
        let target_id = id.to_string();
        store
            .modify_all_with_mask(
                mask,
                Box::new(move |config| {
                    select_vec(config).retain(|item| id_of(item) != target_id);
                    Ok(())
                }),
            )
            .await
    }
}
