use std::sync::Arc;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{DomainConfig, validate_domain_entity};

use super::load_config_snapshot;

/// 域名与 HTTPS 绑定配置应用服务。
///
/// 收口域名严格新建/更新语义、关联证书存在性校验以及删除前的路由引用保护，
/// 防止写入悬空证书 ID 或删除仍在路由中使用的域名。
#[derive(Clone)]
pub(crate) struct DomainApplication {
    store: Arc<dyn ConfigStore>,
}

impl DomainApplication {
    pub(crate) fn new(store: Arc<dyn ConfigStore>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<DomainConfig>> {
        Ok(load_config_snapshot(&self.store).await?.domains.clone())
    }

    /// 严格新建域名配置（重复域名返回 409，引用不存在证书返回 400）。
    pub(crate) async fn create(&self, mut domain: DomainConfig) -> ConfigStoreResult<()> {
        normalize_and_validate(&mut domain)?;
        let domain_name = domain.host.clone();
        self.store
            .modify_all(Box::new(move |config| {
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
            }))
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
            .modify_all(Box::new(move |config| {
                ensure_certificate_exists(config, domain.certificate_id.as_deref())?;
                let existing = config
                    .domains
                    .iter_mut()
                    .find(|item| item.host.eq_ignore_ascii_case(&target_host))
                    .ok_or_else(|| {
                        StoreError::NotFound(format!("未找到要修改的域名: {target_host}"))
                    })?;
                *existing = domain;
                Ok(())
            }))
            .await?;
        log::info!("成功更新域名配置 [host={}]", host);
        Ok(())
    }

    /// 严格删除域名配置，若仍被任意路由的 Host 断言引用则拒绝删除。
    pub(crate) async fn delete(&self, host: &str) -> ConfigStoreResult<()> {
        let target_host = host.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                if let Some(route) = config.routes.iter().find(|route| {
                    route.predicates.host.as_ref().is_some_and(|hosts| {
                        hosts
                            .iter()
                            .any(|item| item.eq_ignore_ascii_case(&target_host))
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
                    return Err(
                        StoreError::NotFound(format!("未找到要删除的域名: {target_host}")).into(),
                    );
                }
                Ok(())
            }))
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
