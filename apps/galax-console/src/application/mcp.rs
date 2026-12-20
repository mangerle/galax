use std::collections::HashMap;
use std::sync::Arc;

use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, StoreError};
use galax_model::{McpServiceConfig, validate_mcp_entity};

use crate::runtime::NodeRuntimeClient;
use galax_common::{McpRuntimeStatus, McpServiceSummary, NodeSelector};

use super::{load_config_snapshot, vec_store};

/// MCP 服务配置应用服务。
#[derive(Clone)]
pub(crate) struct McpApplication {
    runtime_client: Arc<NodeRuntimeClient>,
    store: Arc<dyn ConfigRuntime>,
}

impl McpApplication {
    pub(crate) fn new(
        runtime_client: Arc<NodeRuntimeClient>,
        store: Arc<dyn ConfigRuntime>,
    ) -> Self {
        Self {
            runtime_client,
            store,
        }
    }

    pub(crate) async fn list(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<Vec<McpServiceSummary>> {
        let config = load_config_snapshot(self.store.as_ref());
        let (runtime_services, runtime_unavailable): (HashMap<String, McpRuntimeStatus>, bool) =
            match self.runtime_client.mcp_runtime_statuses(selector).await {
                Ok(statuses) => (
                    statuses
                        .into_iter()
                        .map(|status| (status.service_id.clone(), status))
                        .collect(),
                    false,
                ),
                Err(error) => {
                    log::warn!(
                        "查询 MCP 服务运行态状态失败，降级展示已持久化配置（healthy 全部标记为 false）: {error}"
                    );
                    (HashMap::new(), true)
                }
            };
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
                        (runtime.tool_count, runtime.enabled, None)
                    } else if !service.enabled {
                        (0, false, Some("服务已禁用".to_string()))
                    } else if runtime_unavailable {
                        (0, false, Some("网关节点离线或运行态不可用".to_string()))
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
            .modify_all_with_mask(
                ChangeMask::MCP,
                Box::new(move |config| {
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
                }),
            )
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
            .modify_all_with_mask(
                ChangeMask::MCP,
                Box::new(move |config| {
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
                }),
            )
            .await?;
        log::info!("成功更新 MCP 服务 [id={}]", service_id);
        Ok(())
    }

    pub(crate) async fn delete(&self, service_id: &str) -> ConfigStoreResult<()> {
        vec_store(
            &self.store,
            ChangeMask::MCP,
            |c| &mut c.mcp_services,
            |s| &s.id,
        )
        .delete_strict(service_id, "未找到要删除的 MCP 服务")
        .await?;
        log::info!("成功删除 MCP 服务 [id={}]", service_id);
        Ok(())
    }

    /// 获取 MCP 服务运行时已加载的工具 JSON 明细。
    pub(crate) async fn tools(
        &self,
        selector: &NodeSelector,
        service_id: &str,
    ) -> anyhow::Result<serde_json::Value> {
        self.runtime_client.mcp_tools(selector, service_id).await
    }
}

fn validate_mcp(service: &McpServiceConfig, path_prefix: &str) -> ConfigStoreResult<()> {
    validate_mcp_entity(service, path_prefix)
        .map_err(|error| StoreError::Validation(error.message().to_string()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::*;
    use crate::admin::{NodeRegistryStore, memory::MemoryAdminStore};
    use galax_model::{McpServiceConfig, OpenapiConfig, OpenapiLocation};

    #[tokio::test]
    async fn list_degrades_when_no_gateway_node_online() {
        let dir = tempdir().expect("临时目录应创建成功");
        let path = dir.path().join("gateway-dynamic.yaml");
        std::fs::write(&path, "{}\n").expect("测试配置写入成功");
        let store = crate::test_support::cached_file_store(&path).await;
        store
            .modify_all(Box::new(|config| {
                config.mcp_services.push(McpServiceConfig {
                    id: "demo".to_string(),
                    enabled: true,
                    description: None,
                    base_path: None,
                    upstream: None,
                    tool_governance: Default::default(),
                    openapi: OpenapiConfig {
                        source: OpenapiLocation::Inline {
                            content: "{}".to_string(),
                        },
                        include: Vec::new(),
                        exclude: Vec::new(),
                    },
                });
                Ok(())
            }))
            .await
            .expect("预置 MCP 服务成功");
        let admin: Arc<dyn NodeRegistryStore> = Arc::new(MemoryAdminStore::new());
        let runtime_client =
            Arc::new(NodeRuntimeClient::new(admin, "node-token".to_string().into()).unwrap());
        let app = McpApplication::new(runtime_client, store);

        let services = app
            .list(&NodeSelector::Latest)
            .await
            .expect("无在线节点时也应降级返回 MCP 配置列表");
        assert_eq!(services.len(), 1);
        assert!(!services[0].healthy);
        assert!(
            services[0]
                .error_msg
                .as_deref()
                .is_some_and(|msg| msg.contains("离线") || msg.contains("运行态"))
        );
    }
}
