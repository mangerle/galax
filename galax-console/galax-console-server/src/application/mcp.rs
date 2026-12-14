use std::sync::Arc;

use serde::Serialize;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_core::Gateway;
use galax_model::{McpServiceConfig, validate_mcp_entity};

use super::{load_config_snapshot, vec_store};

/// MCP 服务展示数据（通过 `#[serde(flatten)]` 复用领域模型字段，消除重复定义）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpServiceSummary {
    #[serde(flatten)]
    pub(crate) config: McpServiceConfig,
    /// 网关数据面实际挂载的权威接入路径（优先使用 `base_path`，否则 `{mcp.path_prefix}/{id}`）。
    pub(crate) endpoint_path: String,
    pub(crate) tool_count: usize,
    pub(crate) healthy: bool,
    pub(crate) error_msg: Option<String>,
}

/// MCP 服务配置应用服务。
#[derive(Clone)]
pub(crate) struct McpApplication {
    runtime: Arc<Gateway>,
    store: Arc<dyn ConfigStore>,
}

impl McpApplication {
    pub(crate) fn new(runtime: Arc<Gateway>, store: Arc<dyn ConfigStore>) -> Self {
        Self { runtime, store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<McpServiceSummary>> {
        let config = load_config_snapshot(&self.store).await?;
        let mcp = self.runtime.mcp_snapshot();
        let runtime_services = mcp.registry().services_map();
        let prefix = config.mcp.path_prefix.trim_end_matches('/');
        Ok(config
            .mcp_services
            .iter()
            .map(|service| {
                let endpoint_path = service
                    .base_path
                    .clone()
                    .unwrap_or_else(|| format!("{prefix}/{}", service.id));
                let (tool_count, healthy, error_msg) =
                    if let Some(runtime) = runtime_services.get(&service.id) {
                        (runtime.tools_count(), runtime.enabled, None)
                    } else if !service.enabled {
                        (0, false, Some("服务已禁用".to_string()))
                    } else {
                        (0, false, Some("未就绪或解析规范文件失败".to_string()))
                    };
                McpServiceSummary {
                    config: service.clone(),
                    endpoint_path,
                    tool_count,
                    healthy,
                    error_msg,
                }
            })
            .collect())
    }

    pub(crate) async fn create(&self, service: McpServiceConfig) -> ConfigStoreResult<()> {
        let service_id = service.id.clone();
        self.store
            .modify_all(Box::new(move |config| {
                validate_mcp(&service, &config.mcp.path_prefix)?;
                if config.mcp_services.iter().any(|item| item.id == service.id) {
                    return Err(StoreError::Conflict(format!(
                        "MCP 服务 ID [{}] 已存在",
                        service.id
                    ))
                    .into());
                }
                config.mcp_services.push(service);
                Ok(())
            }))
            .await?;
        log::info!("成功添加 MCP 服务 [id={}]", service_id);
        Ok(())
    }

    pub(crate) async fn update(
        &self,
        service_id: &str,
        service: McpServiceConfig,
    ) -> ConfigStoreResult<()> {
        let service_id_for_modify = service_id.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                let index = config
                    .mcp_services
                    .iter()
                    .position(|item| item.id == service_id_for_modify)
                    .ok_or_else(|| {
                        StoreError::NotFound(format!(
                            "未找到要修改的 MCP 服务: {service_id_for_modify}"
                        ))
                    })?;
                if service.id != service_id_for_modify
                    && config.mcp_services.iter().any(|item| item.id == service.id)
                {
                    return Err(StoreError::Conflict(format!(
                        "新的 MCP 服务 ID [{}] 已存在",
                        service.id
                    ))
                    .into());
                }
                validate_mcp(&service, &config.mcp.path_prefix)?;
                config.mcp_services[index] = service;
                Ok(())
            }))
            .await?;
        log::info!("成功更新 MCP 服务 [id={}]", service_id);
        Ok(())
    }

    pub(crate) async fn delete(&self, service_id: &str) -> ConfigStoreResult<()> {
        vec_store(&self.store, |c| &mut c.mcp_services, |s| &s.id)
            .delete_strict(service_id, "未找到要删除的 MCP 服务")
            .await?;
        log::info!("成功删除 MCP 服务 [id={}]", service_id);
        Ok(())
    }

    /// 直接复用 `McpServiceRuntime` 预序列化工具 JSON 切片，避免查询工具明细时深拷贝整棵 Schema 树。
    pub(crate) fn tools(&self, service_id: &str) -> Arc<[Box<serde_json::value::RawValue>]> {
        let mcp = self.runtime.mcp_snapshot();
        mcp.registry()
            .services_map()
            .get(service_id)
            .map(|runtime| Arc::clone(runtime.tool_raw_values()))
            .unwrap_or_else(|| Arc::from([]))
    }
}

fn validate_mcp(service: &McpServiceConfig, path_prefix: &str) -> ConfigStoreResult<()> {
    validate_mcp_entity(service, path_prefix)
        .map_err(|error| StoreError::Validation(error.message().to_string()))
}
