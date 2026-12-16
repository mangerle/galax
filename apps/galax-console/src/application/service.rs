use std::sync::Arc;

use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, StoreError};
use galax_model::{ServiceConfig, validate_service_entity};

use crate::runtime::NodeRuntimeClient;
use galax_common::{NodeSelector, ServiceNameItem, ServiceSummary};

/// 服务查询与配置应用服务。
#[derive(Clone)]
pub(crate) struct ServiceApplication {
    runtime_client: Arc<NodeRuntimeClient>,
    store: Arc<dyn ConfigRuntime>,
}

impl ServiceApplication {
    pub(crate) fn new(
        runtime_client: Arc<NodeRuntimeClient>,
        store: Arc<dyn ConfigRuntime>,
    ) -> Self {
        Self {
            runtime_client,
            store,
        }
    }

    pub(crate) async fn update(
        &self,
        service_name: &str,
        service: ServiceConfig,
    ) -> ConfigStoreResult<()> {
        validate_service_entity(service_name, &service)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;
        let service_name_for_modify = service_name.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::SERVICES,
                Box::new(move |config| {
                    config.services.insert(service_name_for_modify, service);
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功更新服务 [{}] 的负载均衡配置", service_name);
        Ok(())
    }

    /// 清理指定服务名的自定义服务级配置（用于移除不再存在服务的孤儿配置，回归默认策略）。
    pub(crate) async fn delete_config(&self, service_name: &str) -> ConfigStoreResult<()> {
        let target = service_name.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::SERVICES,
                Box::new(move |config| {
                    if config.services.remove(&target).is_none() {
                        return Err(StoreError::NotFound(format!(
                            "未找到服务 [{target}] 的自定义配置"
                        ))
                        .into());
                    }
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功清理服务 [{}] 的自定义配置", service_name);
        Ok(())
    }

    /// 仅返回服务名称与发现源类型，避免路由/MCP 表单页面拉取全量实例。
    pub(crate) async fn list_names(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<Vec<ServiceNameItem>> {
        self.runtime_client.service_names(selector).await
    }

    pub(crate) async fn list(
        &self,
        selector: &NodeSelector,
        keyword: Option<&str>,
        force_refresh: bool,
    ) -> anyhow::Result<Vec<ServiceSummary>> {
        self.runtime_client
            .services(selector, keyword, force_refresh)
            .await
    }
}
