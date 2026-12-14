use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use openssl::pkey::PKey;
use openssl::x509::X509;
use parking_lot::Mutex;
use serde::Serialize;

use super::load_config_snapshot;
use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{CertificateConfig, validate_certificate_entity};

/// 证书有效期缓存上限，避免频繁更新证书导致内存无界增长。
const MAX_CERT_VALIDITY_CACHE: usize = 512;

/// 按证书 PEM 原文缓存 `(validity_start, validity_end)`，避免每次列表请求重复执行 OpenSSL 解析。
fn cert_validity_cache() -> &'static Mutex<HashMap<String, (String, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 证书展示数据（不含私钥，统一采用 camelCase 字段命名）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CertificateSummary {
    pub(crate) id: String,
    pub(crate) cert: String,
    pub(crate) domains: Vec<String>,
    pub(crate) validity_start: String,
    pub(crate) validity_end: String,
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
        let mut domain_map: HashMap<&str, Vec<String>> =
            HashMap::with_capacity(config.certificates.len());
        for domain in &config.domains {
            if let Some(cert_id) = domain.certificate_id.as_deref() {
                domain_map
                    .entry(cert_id)
                    .or_default()
                    .push(domain.host.clone());
            }
        }

        // 先尝试从内存缓存读取有效期，仅将未命中的证书卸载到阻塞线程池解析
        let mut cached_validities: Vec<Option<(String, String)>> =
            Vec::with_capacity(config.certificates.len());
        let mut uncached: Vec<(usize, String, String)> = Vec::new();
        {
            let cache = cert_validity_cache().lock();
            for (idx, cert) in config.certificates.iter().enumerate() {
                if let Some(pair) = cache.get(&cert.cert) {
                    cached_validities.push(Some(pair.clone()));
                } else {
                    cached_validities.push(None);
                    uncached.push((idx, cert.id.clone(), cert.cert.clone()));
                }
            }
        }

        if !uncached.is_empty() {
            let parsed = tokio::task::spawn_blocking(move || {
                uncached
                    .into_iter()
                    .map(|(idx, id, pem)| {
                        let validity = parse_x509_validity(&id, &pem);
                        (idx, pem, validity)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|error| anyhow::anyhow!("TLS 证书摘要解析任务 join 失败: {error}"))?;

            let mut cache = cert_validity_cache().lock();
            if cache.len() + parsed.len() > MAX_CERT_VALIDITY_CACHE {
                cache.clear();
            }
            for (idx, pem, validity) in parsed {
                cache.insert(pem, validity.clone());
                cached_validities[idx] = Some(validity);
            }
        }

        Ok(config
            .certificates
            .iter()
            .enumerate()
            .map(|(idx, certificate)| {
                let (validity_start, validity_end) =
                    cached_validities[idx].clone().unwrap_or_default();
                CertificateSummary {
                    id: certificate.id.clone(),
                    cert: certificate.cert.clone(),
                    domains: domain_map
                        .remove(certificate.id.as_str())
                        .unwrap_or_default(),
                    validity_start,
                    validity_end,
                }
            })
            .collect())
    }

    pub(crate) async fn save(&self, mut cert: CertificateConfig) -> ConfigStoreResult<()> {
        if cert.key.trim().is_empty() {
            let snapshot = load_config_snapshot(&self.store)
                .await
                .map_err(|error| StoreError::from_anyhow("读取已有证书私钥", error))?;
            cert.key = resolve_private_key(&snapshot.certificates, &cert.id, &cert.key)?;
        }
        validate_certificate_entity(&cert)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;

        // 将 OpenSSL PEM 解析与公私钥配对校验卸载至阻塞线程池，避免在配置写锁内阻塞 Tokio worker
        let cert_id = cert.id.clone();
        let validated = tokio::task::spawn_blocking(move || verify_certificate_pem(cert))
            .await
            .map_err(|error| {
                StoreError::from_anyhow("TLS 证书校验任务 join 失败", error.into())
            })??;

        self.store
            .modify_all(Box::new(move |config| {
                config.certificates.retain(|item| item.id != validated.id);
                config.certificates.push(validated);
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

fn parse_x509_validity(cert_id: &str, pem: &str) -> (String, String) {
    if let Ok(x509) = X509::from_pem(pem.as_bytes()) {
        (x509.not_before().to_string(), x509.not_after().to_string())
    } else {
        log::warn!("证书 [id={}] 有效期解析失败，返回空值", cert_id);
        (String::new(), String::new())
    }
}

fn verify_certificate_pem(cert: CertificateConfig) -> ConfigStoreResult<CertificateConfig> {
    let x509 = X509::from_pem(cert.cert.as_bytes())
        .map_err(|_| StoreError::Validation("证书内容不是合法的 PEM 格式,无法解析".to_string()))?;
    let private_key = PKey::private_key_from_pem(cert.key.as_bytes())
        .map_err(|_| StoreError::Validation("私钥不是合法的 PEM 格式,无法解析".to_string()))?;
    ensure_key_pair(&x509, &private_key)?;
    Ok(cert)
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
