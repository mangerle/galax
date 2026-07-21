//! 服务发现客户端构造:从 [`DiscoveryConfig`] 构造对应的 [`DiscoveryClient`] 实现。

use crate::client::DiscoveryClient;
use crate::{NacosDiscoveryClient, StaticDiscoveryClient};
use anyhow::Result;
use galax_common::DiscoveryConfig;
use std::sync::Arc;

/// 从单个 [`DiscoveryConfig`] 构造对应的 discovery client。
///
/// 用于:
/// - 启动期批量构造(见 `galax::dynamic_route::build_discovery_client`);
/// - 运行期 `DiscoverySourceUpserted` 事件处理(数据面 `add_client`)。
///
/// `id` 为空时按类型兜底生成(Static 用服务名、Nacos 用 server_addr),
/// 保证运行期可定位;兜底 id 在多源场景下可能冲突,生产环境应显式提供 id。
pub async fn build_discovery_client_from_config(
    config: &DiscoveryConfig,
) -> Result<Arc<dyn DiscoveryClient>> {
    // id 为空时兜底生成(与 ConfigStore 种子写入的 ensure_id 对齐,保证两端 id 一致)
    let mut config = config.clone();
    config.ensure_id();
    // 实例 service_name/instance_id 为空时兜底(静态配置可不填,运行期保证非空)
    config.ensure_instances();
    let client_id = config.id().to_string();
    match &config {
        DiscoveryConfig::Static { services, .. } => {
            log::info!(
                "构造静态发现客户端(id={}, 服务数={})",
                client_id,
                services.len()
            );
            Ok(
                Arc::new(StaticDiscoveryClient::new(client_id, services.clone()))
                    as Arc<dyn DiscoveryClient>,
            )
        }
        DiscoveryConfig::Nacos {
            server_addr,
            namespace,
            group,
            username,
            password,
            ..
        } => {
            log::info!(
                "构造 Nacos 发现客户端(id={}, server_addr={}, namespace={}, group={}, 认证={})",
                client_id,
                server_addr,
                namespace.as_deref().unwrap_or("public"),
                group.as_deref().unwrap_or("DEFAULT_GROUP"),
                username.is_some()
            );
            let client = NacosDiscoveryClient::new(
                client_id,
                server_addr.clone(),
                namespace.clone(),
                group.clone(),
                username.clone(),
                password.clone(),
            )
            .await?;
            Ok(Arc::new(client) as Arc<dyn DiscoveryClient>)
        }
    }
}
