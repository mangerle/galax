use std::sync::Arc;

use serde::Serialize;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{ConfigValidationError, McpServiceConfig, OpenapiConfig, validate_mcp_entity};
use galax_runtime_api::RuntimeReadModel;

use super::load_config_snapshot;

/// MCP 服务展示数据。
#[derive(Debug, Clone, Serialize)]
pub(crate) struct McpServiceSummary {
    pub(crate) id: String,
    pub(crate) enabled: bool,
    pub(crate) description: Option<String>,
    pub(crate) base_path: Option<String>,
    pub(crate) openapi: OpenapiConfig,
    pub(crate) upstream: Option<String>,
    pub(crate) tool_count: usize,
    pub(crate) healthy: bool,
    pub(crate) error_msg: Option<String>,
}

/// MCP 工具展示数据。
#[derive(Debug, Clone, Serialize)]
pub(crate) struct McpToolSummary {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) input_schema: serde_json::Value,
}

/// MCP 服务配置应用服务。
#[derive(Clone)]
pub(crate) struct McpApplication {
    runtime: Arc<dyn RuntimeReadModel>,
    store: Arc<dyn ConfigStore>,
}

impl McpApplication {
    pub(crate) fn new(runtime: Arc<dyn RuntimeReadModel>, store: Arc<dyn ConfigStore>) -> Self {
        Self { runtime, store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<McpServiceSummary>> {
        let config = load_config_snapshot(&self.store).await?;
        let mcp = self.runtime.mcp_snapshot();
        let runtime_services = mcp.registry().services_map();
        Ok(config
            .mcp_services
            .iter()
            .map(|service| {
                let (tool_count, healthy, error_msg) =
                    if let Some(runtime) = runtime_services.get(&service.id) {
                        (runtime.tools_count(), runtime.enabled, None)
                    } else if !service.enabled {
                        (0, false, Some("服务已禁用".to_string()))
                    } else {
                        (0, false, Some("未就绪或解析规范文件失败".to_string()))
                    };
                McpServiceSummary {
                    id: service.id.clone(),
                    enabled: service.enabled,
                    description: service.description.clone(),
                    base_path: service.base_path.clone(),
                    openapi: service.openapi.clone(),
                    upstream: service.upstream.clone(),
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
        let service_id_for_modify = service_id.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                let before = config.mcp_services.len();
                config
                    .mcp_services
                    .retain(|item| item.id != service_id_for_modify);
                if config.mcp_services.len() == before {
                    return Err(StoreError::NotFound(format!(
                        "未找到要删除的 MCP 服务: {service_id_for_modify}"
                    ))
                    .into());
                }
                Ok(())
            }))
            .await?;
        log::info!("成功删除 MCP 服务 [id={}]", service_id);
        Ok(())
    }

    pub(crate) fn tools(&self, service_id: &str) -> Vec<McpToolSummary> {
        let mcp = self.runtime.mcp_snapshot();
        mcp.registry()
            .services_map()
            .get(service_id)
            .map(|runtime| {
                runtime
                    .meta_map()
                    .values()
                    .map(|tool| McpToolSummary {
                        name: tool.tool_name.clone(),
                        description: tool.description.clone(),
                        input_schema: serde_json::to_value(&tool.input_schema).unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn validate_mcp(service: &McpServiceConfig, path_prefix: &str) -> ConfigStoreResult<()> {
    validate_mcp_entity(service, path_prefix).map_err(|error| {
        if error.downcast_ref::<ConfigValidationError>().is_some() {
            StoreError::Validation(error.to_string())
        } else {
            StoreError::from_anyhow("校验 MCP 服务配置", error)
        }
    })
}
