//! TLS 证书 PEM 解析、公私钥配对校验与有效期缓存。

use std::sync::OnceLock;

use chrono::{DateTime, SecondsFormat, Utc};
use mini_moka::sync::Cache;
use openssl::asn1::{Asn1Time, Asn1TimeRef};
use openssl::pkey::PKey;
use openssl::x509::X509;
use sha2::{Digest, Sha256};

use galax_config::{ConfigStoreResult, StoreError};
use galax_model::{CertificateConfig, SecretString};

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

/// 批量解析证书有效期：优先命中 LRU 缓存，未命中项卸载到阻塞线程池解析。
pub(super) async fn resolve_certificate_validities(
    certificates: &[CertificateConfig],
) -> anyhow::Result<Vec<(String, String)>> {
    let cache = cert_validity_cache();
    let mut cached_validities: Vec<Option<(String, String)>> =
        Vec::with_capacity(certificates.len());
    let mut uncached: Vec<(usize, String, [u8; 32], String)> = Vec::new();
    for (idx, cert) in certificates.iter().enumerate() {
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

    Ok(cached_validities
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect())
}

fn format_asn1_iso8601(time: &Asn1TimeRef) -> String {
    if let Ok(epoch) = Asn1Time::from_unix(0)
        && let Ok(diff) = epoch.diff(time)
    {
        let total_secs = i64::from(diff.days)
            .saturating_mul(86_400)
            .saturating_add(i64::from(diff.secs));
        if let Some(dt) = DateTime::<Utc>::from_timestamp(total_secs, 0) {
            return dt.to_rfc3339_opts(SecondsFormat::Secs, true);
        }
    }
    time.to_string()
}

fn parse_x509_validity(cert_id: &str, pem: &str) -> (String, String) {
    if let Ok(x509) = X509::from_pem(pem.as_bytes()) {
        (
            format_asn1_iso8601(x509.not_before()),
            format_asn1_iso8601(x509.not_after()),
        )
    } else {
        log::warn!("证书 [id={}] 有效期解析失败，返回空值", cert_id);
        (String::new(), String::new())
    }
}

pub(super) fn verify_certificate_pem(
    cert: CertificateConfig,
) -> ConfigStoreResult<CertificateConfig> {
    let x509 = X509::from_pem(cert.cert.as_bytes())
        .map_err(|_| StoreError::Validation("证书内容不是合法的 PEM 格式,无法解析".to_string()))?;
    let private_key = PKey::private_key_from_pem(cert.key.expose_secret().as_bytes())
        .map_err(|_| StoreError::Validation("私钥不是合法的 PEM 格式,无法解析".to_string()))?;
    ensure_key_pair(&x509, &private_key)?;
    Ok(cert)
}

pub(super) fn resolve_private_key(
    certificates: &[CertificateConfig],
    name: &str,
    submitted_key: &str,
) -> ConfigStoreResult<SecretString> {
    if !submitted_key.trim().is_empty() {
        return Ok(SecretString::new(submitted_key));
    }
    certificates
        .iter()
        .find(|item| item.id == name)
        .map(|item| item.key.clone())
        .filter(|key| !key.expose_secret().trim().is_empty())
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
