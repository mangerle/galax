use std::sync::Arc;

use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, StoreError};
use galax_model::{DomainConfig, validate_domain_entity};

use super::load_config_snapshot;

/// 域名与 HTTPS 绑定配置应用服务。
///
/// 收口域名严格新建/更新语义、关联证书存在性校验以及删除前的路由引用保护，
/// 防止写入悬空证书 ID 或删除仍在路由中使用的域名。
#[derive(Clone)]
pub(crate) struct DomainApplication {
    store: Arc<dyn ConfigRuntime>,
}

impl DomainApplication {
    pub(crate) fn new(store: Arc<dyn ConfigRuntime>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<DomainConfig>> {
        Ok(load_config_snapshot(self.store.as_ref()).domains.clone())
    }

    /// 严格新建域名配置（重复域名返回 409，引用不存在证书返回 400）。
    pub(crate) async fn create(&self, mut domain: DomainConfig) -> ConfigStoreResult<()> {
        normalize_and_validate(&mut domain)?;
        let domain_name = domain.host.clone();
        self.store
            .modify_all_with_mask(
                ChangeMask::TLS,
                Box::new(move |config| {
                    if config
                        .domains
                        .iter()
                        .any(|item| item.host.eq_ignore_ascii_case(&domain.host))
                    {
                        return Err(
                            StoreError::Conflict(format!("域名 [{}] 已存在", domain.host)).into(),
                        );
                    }
                    ensure_certificate_exists(config, domain.certificate_id.as_deref())?;
                    config.domains.push(domain);
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功创建域名配置 [host={}]", domain_name);
        Ok(())
    }

    /// 严格更新已有域名配置（目标不存在返回 404，引用不存在证书返回 400）。
    pub(crate) async fn update(
        &self,
        host: &str,
        mut domain: DomainConfig,
    ) -> ConfigStoreResult<()> {
        normalize_and_validate(&mut domain)?;
        let target_host = host.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::TLS,
                Box::new(move |config| {
                    let index = config
                        .domains
                        .iter()
                        .position(|item| item.host.eq_ignore_ascii_case(&target_host))
                        .ok_or_else(|| {
                            StoreError::NotFound(format!("未找到要修改的域名: {target_host}"))
                        })?;
                    ensure_certificate_exists(config, domain.certificate_id.as_deref())?;
                    config.domains[index] = domain;
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功更新域名配置 [host={}]", host);
        Ok(())
    }

    /// 严格删除域名配置，若仍被任意路由的 Host 断言引用则拒绝删除。
    pub(crate) async fn delete(&self, host: &str) -> ConfigStoreResult<()> {
        let target_host = host.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::TLS,
                Box::new(move |config| {
                    if let Some(route) = config.routes.iter().find(|route| {
                        route.predicates.host.as_ref().is_some_and(|hosts| {
                            hosts
                                .iter()
                                .any(|item| item.eq_ignore_ascii_case(&target_host))
                        }) || route.predicates.header.as_ref().is_some_and(|headers| {
                            headers.iter().any(|(name, rule)| {
                                name.eq_ignore_ascii_case("host") && rule.matches(&target_host)
                            })
                        })
                    }) {
                        return Err(StoreError::Conflict(format!(
                            "域名 [{}] 正在被路由 [{}] 引用，请先解绑后再删除",
                            target_host, route.id
                        ))
                        .into());
                    }
                    let before = config.domains.len();
                    config
                        .domains
                        .retain(|item| !item.host.eq_ignore_ascii_case(&target_host));
                    if config.domains.len() == before {
                        return Err(StoreError::NotFound(format!(
                            "未找到要删除的域名: {target_host}"
                        ))
                        .into());
                    }
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功删除域名 [host={}]", host);
        Ok(())
    }
}

fn normalize_and_validate(domain: &mut DomainConfig) -> ConfigStoreResult<()> {
    domain.certificate_id = domain
        .certificate_id
        .take()
        .filter(|value| !value.trim().is_empty());
    validate_domain_entity(domain)
        .map_err(|error| StoreError::Validation(error.message().to_string()))
}

fn ensure_certificate_exists(
    config: &galax_model::DynamicConfig,
    certificate_id: Option<&str>,
) -> anyhow::Result<()> {
    if let Some(cert_id) = certificate_id
        && !config.certificates.iter().any(|cert| cert.id == cert_id)
    {
        return Err(StoreError::Validation(format!(
            "关联的 TLS 证书 [{cert_id}] 不存在，请先在证书管理中创建"
        ))
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;

    use crate::test_support::cached_file_store;
    use galax_model::{CertificateConfig, HttpsMode, RouteDefinition};
    use tempfile::{TempDir, tempdir};

    use super::*;

    async fn test_domain_app() -> (TempDir, Arc<dyn ConfigRuntime>, DomainApplication) {
        let dir = tempdir().expect("临时目录应创建成功");
        let path = dir.path().join("gateway-dynamic.yaml");
        fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let store = cached_file_store(&path).await;
        let app = DomainApplication::new(store.clone());
        (dir, store, app)
    }

    #[tokio::test]
    async fn domain_crud_enforces_strict_rest_and_cross_resource_integrity() {
        let (_dir, store, app) = test_domain_app().await;

        // 1. 绑定不存在证书应被拦截
        let missing_cert = DomainConfig {
            host: "api.example.com".to_string(),
            https_mode: HttpsMode::On,
            certificate_id: Some("missing-cert".to_string()),
            client_auth: None,
        };
        assert!(matches!(
            app.create(missing_cert).await,
            Err(StoreError::Validation(_))
        ));

        // 2. 预置证书后创建成功，重名创建返回 409 Conflict
        store
            .modify_all(Box::new(|cfg| {
                cfg.certificates.push(CertificateConfig {
                    id: "cert-main".to_string(),
                    cert: "dummy-cert".to_string(),
                    key: "dummy-key".into(),
                });
                Ok(())
            }))
            .await
            .expect("预置证书应成功");

        let valid = DomainConfig {
            host: "api.example.com".to_string(),
            https_mode: HttpsMode::On,
            certificate_id: Some("cert-main".to_string()),
            client_auth: None,
        };
        app.create(valid.clone()).await.expect("新建域名应成功");
        assert!(matches!(
            app.create(valid).await,
            Err(StoreError::Conflict(_))
        ));

        // 3. 更新不存在域名返回 404，更新已有域名成功
        let updated = DomainConfig {
            host: "api.example.com".to_string(),
            https_mode: HttpsMode::Force,
            certificate_id: Some("cert-main".to_string()),
            client_auth: None,
        };
        assert!(matches!(
            app.update("other.example.com", updated.clone()).await,
            Err(StoreError::NotFound(_))
        ));
        app.update("api.example.com", updated)
            .await
            .expect("更新域名应成功");
        let missing_target = DomainConfig {
            host: "missing.example.com".to_string(),
            https_mode: HttpsMode::Off,
            certificate_id: Some("missing-cert".to_string()),
            client_auth: None,
        };
        assert!(
            matches!(
                app.update("missing.example.com", missing_target).await,
                Err(StoreError::NotFound(_))
            ),
            "目标域名不存在时应优先返回 404，而非证书校验失败 400"
        );

        // 4. 被路由引用时禁止删除，解绑后可正常删除
        store
            .modify_all(Box::new(|cfg| {
                let mut route = RouteDefinition::new("r-domain", "lb://svc");
                route.predicates.host = Some(vec!["api.example.com".to_string()]);
                cfg.routes.push(route);
                Ok(())
            }))
            .await
            .expect("预置引用路由应成功");
        assert!(matches!(
            app.delete("api.example.com").await,
            Err(StoreError::Conflict(_))
        ));

        // 历史 header.Host 写法同样必须触发引用保护
        store
            .modify_all(Box::new(|cfg| {
                cfg.routes.clear();
                let mut route = RouteDefinition::new("r-legacy-host", "lb://svc");
                route.predicates.header = Some(HashMap::from([(
                    "Host".to_string(),
                    galax_model::HeaderMatch::Exact("api.example.com".to_string()),
                )]));
                cfg.routes.push(route);
                Ok(())
            }))
            .await
            .expect("预置历史 Host 引用路由应成功");
        assert!(matches!(
            app.delete("api.example.com").await,
            Err(StoreError::Conflict(_))
        ));

        store
            .modify_all(Box::new(|cfg| {
                cfg.routes.clear();
                Ok(())
            }))
            .await
            .expect("清理引用路由应成功");
        app.delete("api.example.com")
            .await
            .expect("解绑后删除域名应成功");
        assert!(app.list().await.expect("查询域名列表应成功").is_empty());
    }
}
