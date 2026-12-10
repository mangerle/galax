use std::sync::Arc;

use openssl::pkey::PKey;
use openssl::x509::X509;
use serde::Serialize;

use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{CertificateConfig, DomainConfig};

use super::load_config_snapshot;

/// 证书展示数据。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CertificateSummary {
    pub(crate) name: String,
    pub(crate) cert: String,
    pub(crate) key: String,
    pub(crate) domains: Vec<String>,
    pub(crate) validity_start: String,
    pub(crate) validity_end: String,
}

/// 域名展示数据。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DomainSummary {
    pub(crate) name: String,
    pub(crate) https_mode: galax_model::HttpsMode,
    pub(crate) cert_identifier: Option<String>,
    pub(crate) create_time: String,
}

/// 证书配置应用服务。
#[derive(Clone)]
pub(crate) struct CertificateApplication {
    store: Arc<dyn ConfigStore>,
}

impl CertificateApplication {
    pub(crate) fn new(store: Arc<dyn ConfigStore>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<CertificateSummary>> {
        let config = load_config_snapshot(&self.store).await?;
        Ok(config
            .certificates
            .iter()
            .map(|certificate| {
                let domains = config
                    .domains
                    .iter()
                    .filter(|domain| domain.certificate_id.as_ref() == Some(&certificate.id))
                    .map(|domain| domain.host.clone())
                    .collect();
                let mut validity_start = String::new();
                let mut validity_end = String::new();
                if let Ok(x509) = X509::from_pem(certificate.cert.as_bytes()) {
                    validity_start = x509.not_before().to_string();
                    validity_end = x509.not_after().to_string();
                } else {
                    log::warn!("证书 [id={}] 有效期解析失败，返回空值", certificate.id);
                }
                CertificateSummary {
                    name: certificate.id.clone(),
                    cert: certificate.cert.clone(),
                    key: String::new(),
                    domains,
                    validity_start,
                    validity_end,
                }
            })
            .collect())
    }

    pub(crate) async fn save(
        &self,
        name: String,
        cert_pem: String,
        key_pem: String,
    ) -> ConfigStoreResult<()> {
        let cert_id = name.clone();
        self.store
            .modify_all(Box::new(move |config| {
                let x509 = X509::from_pem(cert_pem.as_bytes()).map_err(|_| {
                    StoreError::Validation("证书内容不是合法的 PEM 格式,无法解析".to_string())
                })?;
                let key = resolve_private_key(&config.certificates, &name, &key_pem)?;
                let private_key = PKey::private_key_from_pem(key.as_bytes()).map_err(|_| {
                    StoreError::Validation("私钥不是合法的 PEM 格式,无法解析".to_string())
                })?;
                ensure_key_pair(&x509, &private_key)?;
                config.certificates.retain(|item| item.id != name);
                config.certificates.push(CertificateConfig {
                    id: name,
                    cert: cert_pem,
                    key,
                });
                Ok(())
            }))
            .await?;
        log::info!("成功保存证书 [id={}] 到配置", cert_id);
        Ok(())
    }

    pub(crate) async fn delete(&self, certificate_id: &str) -> ConfigStoreResult<()> {
        let id = certificate_id.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                if let Some(domain) = config
                    .domains
                    .iter()
                    .find(|domain| domain.certificate_id.as_deref() == Some(id.as_str()))
                {
                    return Err(StoreError::Conflict(format!(
                        "证书 [{}] 正在被域名 [{}] 引用，请先解绑后再删除",
                        id, domain.host
                    ))
                    .into());
                }
                let before = config.certificates.len();
                config.certificates.retain(|item| item.id != id);
                if config.certificates.len() == before {
                    return Err(StoreError::NotFound(format!("未找到要删除的证书: {id}")).into());
                }
                Ok(())
            }))
            .await?;
        log::info!("成功删除证书 [id={}]", certificate_id);
        Ok(())
    }
}

/// 域名配置应用服务。
#[derive(Clone)]
pub(crate) struct DomainApplication {
    store: Arc<dyn ConfigStore>,
}

impl DomainApplication {
    pub(crate) fn new(store: Arc<dyn ConfigStore>) -> Self {
        Self { store }
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<DomainSummary>> {
        let config = load_config_snapshot(&self.store).await?;
        Ok(config
            .domains
            .iter()
            .map(|domain| DomainSummary {
                name: domain.host.clone(),
                https_mode: domain.https_mode,
                cert_identifier: domain.certificate_id.clone(),
                create_time: String::new(),
            })
            .collect())
    }

    pub(crate) async fn save(&self, domain: DomainConfig) -> ConfigStoreResult<()> {
        let domain_name = domain.host.clone();
        self.store
            .modify_all(Box::new(move |config| {
                if let Some(existing) = config
                    .domains
                    .iter_mut()
                    .find(|item| item.host == domain.host)
                {
                    *existing = domain;
                } else {
                    config.domains.push(domain);
                }
                Ok(())
            }))
            .await?;
        log::info!("成功保存域名配置 [name={}] 到配置", domain_name);
        Ok(())
    }

    pub(crate) async fn delete(&self, domain_name: &str) -> ConfigStoreResult<()> {
        let name = domain_name.to_string();
        self.store
            .modify_all(Box::new(move |config| {
                config.domains.retain(|item| item.host != name);
                Ok(())
            }))
            .await?;
        log::info!("成功删除域名 [name={}]", domain_name);
        Ok(())
    }
}

fn resolve_private_key(
    certificates: &[CertificateConfig],
    name: &str,
    submitted_key: &str,
) -> ConfigStoreResult<String> {
    if !submitted_key.trim().is_empty() {
        return Ok(submitted_key.to_string());
    }
    certificates
        .iter()
        .find(|item| item.id == name)
        .map(|item| item.key.clone())
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| {
            StoreError::Validation("私钥不能为空:新建证书必须提供与证书配对的私钥".to_string())
        })
}

fn ensure_key_pair(
    certificate: &X509,
    private_key: &PKey<openssl::pkey::Private>,
) -> ConfigStoreResult<()> {
    let cert_public = certificate
        .public_key()
        .and_then(|key| key.public_key_to_der())
        .map_err(|_| StoreError::Validation("无法读取证书公钥".to_string()))?;
    let key_public = private_key
        .public_key_to_der()
        .map_err(|_| StoreError::Validation("无法从私钥派生公钥".to_string()))?;
    if cert_public != key_public {
        return Err(StoreError::Validation(
            "证书与私钥不匹配:请确保证书与私钥来自同一对密钥".to_string(),
        ));
    }
    Ok(())
}
