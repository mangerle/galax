use std::collections::HashSet;
use std::sync::Arc;

use serde::Serialize;

use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, StoreError};
use galax_model::{DiscoveryConfig, validate_discovery_source_entity};

use super::{load_config_snapshot, vec_store};
use crate::runtime::NodeRuntimeClient;
use galax_common::NodeSelector;

/// 控制台返回给前端的发现源敏感凭据脱敏哨兵字符串。
pub(crate) const SECRET_MASK: &str = "******";

/// 服务发现源展示数据。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DiscoverySourceSummary {
    pub(crate) id: String,
    #[serde(rename = "type")]
    pub(crate) source_type: String,
    pub(crate) enabled: bool,
    pub(crate) active: bool,
    pub(crate) config: serde_json::Value,
}

/// 服务发现源配置应用服务。
#[derive(Clone)]
pub(crate) struct DiscoveryApplication {
    runtime_client: Arc<NodeRuntimeClient>,
    store: Arc<dyn ConfigRuntime>,
}

impl DiscoveryApplication {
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
    ) -> anyhow::Result<Vec<DiscoverySourceSummary>> {
        let config = load_config_snapshot(self.store.as_ref());
        let active_ids: HashSet<String> = match self
            .runtime_client
            .discovery_active_ids(selector)
            .await
        {
            Ok(ids) => ids,
            Err(error) => {
                log::warn!(
                    "查询运行态发现源生效状态失败，降级展示已持久化配置（active 全部标记为 false）: {error}"
                );
                HashSet::new()
            }
        };
        Ok(config
            .discovery_sources
            .iter()
            .map(|source| DiscoverySourceSummary {
                id: source.id().to_string(),
                source_type: source.type_name().to_string(),
                enabled: source.is_enabled(),
                active: active_ids.contains(source.id()),
                config: to_redacted_json(source),
            })
            .collect())
    }

    pub(crate) async fn create(&self, source: DiscoveryConfig) -> ConfigStoreResult<()> {
        validate_source(&source)?;
        let source_id = source.id().to_string();
        vec_store(
            &self.store,
            ChangeMask::DISCOVERY,
            |c| &mut c.discovery_sources,
            |s| s.id(),
        )
        .create(source, "发现源 ID")
        .await?;
        log::info!("成功添加发现源 [id={}]", source_id);
        Ok(())
    }

    pub(crate) async fn update(
        &self,
        source_id: &str,
        mut source: DiscoveryConfig,
    ) -> ConfigStoreResult<()> {
        validate_source(&source)?;
        let source_id_for_modify = source_id.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::DISCOVERY,
                Box::new(move |config| {
                    let index = config
                        .discovery_sources
                        .iter()
                        .position(|item| item.id() == source_id_for_modify)
                        .ok_or_else(|| {
                            StoreError::NotFound(format!(
                                "未找到要修改的发现源: {source_id_for_modify}"
                            ))
                        })?;
                    if source.id() != source_id_for_modify
                        && config
                            .discovery_sources
                            .iter()
                            .any(|item| item.id() == source.id())
                    {
                        return Err(StoreError::Conflict(format!(
                            "发现源 ID [{}] 已存在",
                            source.id()
                        ))
                        .into());
                    }
                    restore_redacted_secrets(&mut source, &config.discovery_sources[index]);
                    config.discovery_sources[index] = source;
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功更新发现源 [id={}]", source_id);
        Ok(())
    }

    pub(crate) async fn toggle(&self, source_id: &str, enabled: bool) -> ConfigStoreResult<()> {
        let source_id_for_modify = source_id.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::DISCOVERY,
                Box::new(move |config| {
                    let source = config
                        .discovery_sources
                        .iter_mut()
                        .find(|item| item.id() == source_id_for_modify)
                        .ok_or_else(|| {
                            StoreError::NotFound(format!(
                                "未找到要修改的发现源: {source_id_for_modify}"
                            ))
                        })?;
                    source.set_enabled(enabled);
                    Ok(())
                }),
            )
            .await?;
        log::info!(
            "成功{}发现源 [id={}]",
            if enabled { "启用" } else { "停用" },
            source_id
        );
        Ok(())
    }

    pub(crate) async fn delete(&self, source_id: &str) -> ConfigStoreResult<()> {
        vec_store(
            &self.store,
            ChangeMask::DISCOVERY,
            |c| &mut c.discovery_sources,
            |s| s.id(),
        )
        .delete_strict(source_id, "未找到要删除的发现源")
        .await?;
        log::info!("成功删除发现源 [id={}]", source_id);
        Ok(())
    }
}

fn validate_source(source: &DiscoveryConfig) -> ConfigStoreResult<()> {
    validate_discovery_source_entity(source)
        .map_err(|error| StoreError::Validation(error.message().to_string()))
}

/// 序列化为面向控制台/外部展示的 JSON，对所有含密码或 Token 的发现源变体统一脱敏。
fn to_redacted_json(source: &DiscoveryConfig) -> serde_json::Value {
    let mut value = serde_json::to_value(source).unwrap_or(serde_json::json!(null));
    match source {
        DiscoveryConfig::Nacos { password, .. } | DiscoveryConfig::Eureka { password, .. } => {
            if password.is_some()
                && let Some(object) = value.as_object_mut()
            {
                object.insert("password".to_string(), serde_json::json!(SECRET_MASK));
            }
        }
        DiscoveryConfig::Kubernetes { bearer_token, .. } => {
            if bearer_token.is_some()
                && let Some(object) = value.as_object_mut()
            {
                object.insert("bearer_token".to_string(), serde_json::json!(SECRET_MASK));
            }
        }
        DiscoveryConfig::Static { .. } | DiscoveryConfig::Dns { .. } => {}
    }
    value
}

/// 还原更新请求中以脱敏哨兵占位提交的密码，保留已持久化的真实密码。
fn restore_redacted_secrets(new_source: &mut DiscoveryConfig, original: &DiscoveryConfig) {
    match (new_source, original) {
        (
            DiscoveryConfig::Nacos {
                password: new_password,
                ..
            },
            DiscoveryConfig::Nacos {
                password: old_password,
                ..
            },
        )
        | (
            DiscoveryConfig::Eureka {
                password: new_password,
                ..
            },
            DiscoveryConfig::Eureka {
                password: old_password,
                ..
            },
        ) => {
            if new_password
                .as_ref()
                .is_some_and(|password| password.expose_secret() == SECRET_MASK)
            {
                *new_password = old_password.clone();
            }
        }
        (
            DiscoveryConfig::Kubernetes {
                bearer_token: new_token,
                ..
            },
            DiscoveryConfig::Kubernetes {
                bearer_token: old_token,
                ..
            },
        ) => {
            if new_token
                .as_ref()
                .is_some_and(|token| token.expose_secret() == SECRET_MASK)
            {
                *new_token = old_token.clone();
            }
        }
        (DiscoveryConfig::Static { .. }, _)
        | (DiscoveryConfig::Dns { .. }, _)
        | (DiscoveryConfig::Nacos { .. }, _)
        | (DiscoveryConfig::Eureka { .. }, _)
        | (DiscoveryConfig::Kubernetes { .. }, _) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_redacts_and_restores_nacos_and_eureka_passwords() {
        let eureka = DiscoveryConfig::Eureka {
            id: "eu-1".to_string(),
            enabled: true,
            service_urls: vec!["http://127.0.0.1:8761/eureka".to_string()],
            refresh_interval_secs: 5,
            username: Some("admin".to_string()),
            password: Some("eureka-secret".into()),
        };
        let redacted = to_redacted_json(&eureka);
        assert_eq!(redacted["password"], SECRET_MASK);

        let mut updated = DiscoveryConfig::Eureka {
            id: "eu-1".to_string(),
            enabled: true,
            service_urls: vec!["http://127.0.0.1:8761/eureka".to_string()],
            refresh_interval_secs: 10,
            username: Some("admin".to_string()),
            password: Some(SECRET_MASK.into()),
        };
        restore_redacted_secrets(&mut updated, &eureka);
        match &updated {
            DiscoveryConfig::Eureka { password, .. } => {
                assert_eq!(
                    password.as_ref().map(|value| value.expose_secret()),
                    Some("eureka-secret")
                );
            }
            _ => unreachable!(),
        }

        let original_nacos = DiscoveryConfig::Nacos {
            id: "na-1".to_string(),
            enabled: true,
            server_addr: "http://127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            username: Some("nacos".to_string()),
            password: Some("old-secret".into()),
        };
        let mut updated_nacos = DiscoveryConfig::Nacos {
            id: "na-1".to_string(),
            enabled: true,
            server_addr: "http://127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            username: Some("nacos".to_string()),
            password: Some("new-secret".into()),
        };
        restore_redacted_secrets(&mut updated_nacos, &original_nacos);
        match &updated_nacos {
            DiscoveryConfig::Nacos { password, .. } => {
                assert_eq!(
                    password.as_ref().map(|value| value.expose_secret()),
                    Some("new-secret")
                );
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod list_degrade_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use tempfile::tempdir;

    use super::*;
    use crate::admin::{NodeRegistryStore, memory::MemoryAdminStore};

    #[tokio::test]
    async fn list_degrades_when_no_gateway_node_online() {
        let dir = tempdir().expect("临时目录应创建成功");
        let path = dir.path().join("gateway-dynamic.yaml");
        std::fs::write(&path, "{}\n").expect("测试配置写入成功");
        let store = crate::test_support::cached_file_store(&path).await;
        store
            .modify_all(Box::new(|config| {
                config.discovery_sources.push(DiscoveryConfig::Static {
                    id: "static-demo".to_string(),
                    enabled: true,
                    services: HashMap::from([(
                        "svc".to_string(),
                        vec![galax_model::ServiceInstance {
                            instance_id: "inst-1".to_string(),
                            service_name: "svc".to_string(),
                            ip: "127.0.0.1".to_string(),
                            port: 8080,
                            metadata: HashMap::new(),
                            weight: 1,
                            sni_host: None,
                        }],
                    )]),
                });
                Ok(())
            }))
            .await
            .expect("预置发现源成功");
        let admin: Arc<dyn NodeRegistryStore> = Arc::new(MemoryAdminStore::new());
        let runtime_client =
            Arc::new(NodeRuntimeClient::new(admin, "node-token".to_string().into()).unwrap());
        let app = DiscoveryApplication::new(runtime_client, store);

        let sources = app
            .list(&NodeSelector::Latest)
            .await
            .expect("无在线节点时也应降级返回发现源配置列表");
        assert_eq!(sources.len(), 1);
        assert!(!sources[0].active);
        assert_eq!(sources[0].id, "static-demo");
    }
}
