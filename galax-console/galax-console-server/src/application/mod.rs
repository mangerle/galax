//! 控制台应用服务层。
//!
//! HTTP handler 仅负责请求解析、DTO 转换与状态码映射；配置读写、业务校验、冲突检测和
//! 查询聚合统一收敛到本层，避免 handler 直接持有并修改 `ConfigStore` 中的业务状态。

use std::sync::Arc;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::DynamicConfig;

mod discovery;
mod mcp;
mod plugin;
mod route;
mod service;
mod tls;
mod user;

pub(crate) use discovery::DiscoveryApplication;
pub(crate) use mcp::McpApplication;
pub(crate) use plugin::GlobalPluginApplication;
pub(crate) use route::RouteApplication;
pub(crate) use service::{ServiceApplication, ServiceSummary};
pub(crate) use tls::{CertificateApplication, DomainApplication};
pub(crate) use user::UserApplication;

/// 读取配置仓库维护的权威共享快照。
///
/// 自定义测试仓库未提供快照能力时退化为一次后端加载；生产配置仓库由 `CachedConfigStore`
/// 保证快照与写入提交同源。
pub(crate) async fn load_config_snapshot(
    store: &Arc<dyn ConfigStore>,
) -> anyhow::Result<Arc<DynamicConfig>> {
    if let Some(snapshot) = store.snapshot() {
        return Ok(snapshot);
    }
    Ok(Arc::new(store.load_config().await?))
}

/// 通用按 ID 删除动态配置集合中的单个元素，未命中时返回 `StoreError::NotFound`。
pub(crate) async fn delete_vec_item_by_id<T, FList, FId>(
    store: &Arc<dyn ConfigStore>,
    select_vec: FList,
    id_of: FId,
    id: &str,
    not_found_prefix: &str,
) -> ConfigStoreResult<()>
where
    FList: Fn(&mut DynamicConfig) -> &mut Vec<T> + Send + 'static,
    FId: Fn(&T) -> &str + Send + 'static,
{
    let target_id = id.to_string();
    let prefix = not_found_prefix.to_string();
    store
        .modify_all(Box::new(move |config| {
            let items = select_vec(config);
            let before = items.len();
            items.retain(|item| id_of(item) != target_id);
            if items.len() == before {
                return Err(StoreError::NotFound(format!("{prefix}: {target_id}")).into());
            }
            Ok(())
        }))
        .await
}
