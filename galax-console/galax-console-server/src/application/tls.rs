use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use mini_moka::sync::Cache;
use openssl::pkey::PKey;
use openssl::x509::X509;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::load_config_snapshot;
use galax_config::{ConfigStore, ConfigStoreResult, StoreError};
use galax_model::{CertificateConfig, validate_certificate_entity};

/// 证书有效期 LRU 缓存上限，避免频繁更新证书导致内存无界增长。
const MAX_CERT_VALIDITY_CACHE: u64 = 512;

/// 按证书 PEM 的 SHA-256 摘要缓存 `(validity_start, validity_end)`：
/// 避免以数 KB PEM 原文作键带来内存与哈希开销，并借助 LRU 淘汰替代整表清空。
fn cert_validity_cache() -> &'static Cache<[u8; 32], (String, String)> {
    static CACHE: OnceLock<Cache<[u8; 32], (String, String)>> = OnceLock::new();
    CACHE.get_or_init(|| Cache::new(MAX_CERT_VALIDITY_CACHE))
}

fn pem_digest(pem: &str) -> [u8; 32] {
    Sha256::digest(pem.as_bytes()).into()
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

    /// 仅返回已配置证书的 ID 列表（不含 PEM 与私钥），供普通用户在域名管理中安全绑定证书。
    pub(crate) async fn list_names(&self) -> anyhow::Result<Vec<String>> {
        let config = load_config_snapshot(&self.store).await?;
        let mut names: Vec<String> = config
            .certificates
            .iter()
            .map(|certificate| certificate.id.clone())
            .collect();
        names.sort();
        Ok(names)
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

        // 先尝试从内存 LRU 缓存读取有效期，仅将未命中的证书卸载到阻塞线程池解析
        let cache = cert_validity_cache();
        let mut cached_validities: Vec<Option<(String, String)>> =
            Vec::with_capacity(config.certificates.len());
        let mut uncached: Vec<(usize, String, [u8; 32], String)> = Vec::new();
        for (idx, cert) in config.certificates.iter().enumerate() {
            let digest = pem_digest(&cert.cert);
            if let Some(pair) = cache.get(&digest) {
                cached_validities.push(Some(pair));
            } else {
                cached_validities.push(None);
                uncached.push((idx, cert.id.clone(), digest, cert.cert.clone()));
            }
        }

        if !uncached.is_empty() {
            let parsed = tokio::task::spawn_blocking(move || {
                uncached
                    .into_iter()
                    .map(|(idx, id, digest, pem)| {
                        let validity = parse_x509_validity(&id, &pem);
                        (idx, digest, validity)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|error| anyhow::anyhow!("TLS 证书摘要解析任务 join 失败: {error}"))?;

            for (idx, digest, validity) in parsed {
                cache.insert(digest, validity.clone());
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

    /// 严格新建 TLS 证书（私钥必填，重复 ID 返回 409 Conflict）。
    pub(crate) async fn create(&self, cert: CertificateConfig) -> ConfigStoreResult<()> {
        if cert.key.trim().is_empty() {
            return Err(StoreError::Validation(
                "私钥不能为空:新建证书必须提供与证书配对的私钥".to_string(),
            ));
        }
        validate_certificate_entity(&cert)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;

        let cert_id = cert.id.clone();
        let validated = tokio::task::spawn_blocking(move || verify_certificate_pem(cert))
            .await
            .map_err(|error| {
                StoreError::from_anyhow("TLS 证书校验任务 join 失败", error.into())
            })??;

        self.store
            .modify_all(Box::new(move |config| {
                if config
                    .certificates
                    .iter()
                    .any(|item| item.id == validated.id)
                {
                    return Err(
                        StoreError::Conflict(format!("证书 ID [{}] 已存在", validated.id)).into(),
                    );
                }
                config.certificates.push(validated);
                Ok(())
            }))
            .await?;
        log::info!("成功创建证书 [id={}]", cert_id);
        Ok(())
    }

    /// 严格更新已有 TLS 证书（不存在返回 404 NotFound，私钥留空时保留原私钥并校验未并发变更）。
    pub(crate) async fn update(
        &self,
        certificate_id: &str,
        mut cert: CertificateConfig,
    ) -> ConfigStoreResult<()> {
        // 若提交时私钥留空，记录预校验阶段依赖的旧私钥，并在原子提交时核验未被并发修改，
        // 消除先读快照再写配置之间的 TOCTOU 竞态。
        let expected_existing_key = if cert.key.trim().is_empty() {
            let snapshot = load_config_snapshot(&self.store)
                .await
                .map_err(|error| StoreError::from_anyhow("读取已有证书私钥", error))?;
            let existing_key =
                resolve_private_key(&snapshot.certificates, certificate_id, &cert.key)?;
            cert.key = existing_key.clone();
            Some(existing_key)
        } else {
            None
        };
        validate_certificate_entity(&cert)
            .map_err(|error| StoreError::Validation(error.message().to_string()))?;

        // 将 OpenSSL PEM 解析与公私钥配对校验卸载至阻塞线程池，避免在配置写锁内阻塞 Tokio worker
        let cert_id = certificate_id.to_string();
        let validated = tokio::task::spawn_blocking(move || verify_certificate_pem(cert))
            .await
            .map_err(|error| {
                StoreError::from_anyhow("TLS 证书校验任务 join 失败", error.into())
            })??;

        let target_id = cert_id.clone();
        self.store
            .modify_all(Box::new(move |config| {
                let existing = config
                    .certificates
                    .iter_mut()
                    .find(|item| item.id == target_id)
                    .ok_or_else(|| {
                        StoreError::NotFound(format!("未找到要修改的证书: {target_id}"))
                    })?;
                if let Some(expected_key) = expected_existing_key.as_deref()
                    && existing.key != expected_key
                {
                    return Err(StoreError::Conflict(format!(
                        "证书 [{}] 私钥已被其他操作修改，请刷新后重试",
                        target_id
                    ))
                    .into());
                }
                *existing = validated;
                Ok(())
            }))
            .await?;
        log::info!("成功更新证书 [id={}]", cert_id);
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
