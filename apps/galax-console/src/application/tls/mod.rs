//! TLS 证书配置应用服务：校验、严格 CRUD 与有效期展示。

use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;

use super::load_config_snapshot;
use galax_config::{ChangeMask, ConfigRuntime, ConfigStoreResult, StoreError};
use galax_model::{CertificateConfig, validate_certificate_entity};

mod acme;
mod pem;

pub(crate) use acme::{
    AcmeIssueRequest, AcmeIssueResult, CertificateRenewalStatus, DEFAULT_RENEWAL_BEFORE_DAYS,
    evaluate_certificate_renewals, issue_or_renew_certificate,
};
use pem::{resolve_certificate_validities, verify_certificate_pem};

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
    store: Arc<dyn ConfigRuntime>,
}

impl CertificateApplication {
    pub(crate) fn new(store: Arc<dyn ConfigRuntime>) -> Self {
        Self { store }
    }

    /// 仅返回已配置证书的 ID 列表（不含 PEM 与私钥），供普通用户在域名管理中安全绑定证书。
    pub(crate) async fn list_names(&self) -> anyhow::Result<Vec<String>> {
        let config = load_config_snapshot(self.store.as_ref());
        let mut names: Vec<String> = config
            .certificates
            .iter()
            .map(|certificate| certificate.id.clone())
            .collect();
        names.sort();
        Ok(names)
    }

    /// 评估全部证书距到期剩余天数及是否进入 30 天自动续签窗口。
    pub(crate) fn renewal_status(&self) -> Vec<CertificateRenewalStatus> {
        let config = load_config_snapshot(self.store.as_ref());
        evaluate_certificate_renewals(&config.certificates, DEFAULT_RENEWAL_BEFORE_DAYS)
    }

    /// 通过独立 ACME 引擎签发或续签指定证书（HTTP-01 / DNS-01 Webhook）并热推送全集群。
    pub(crate) async fn issue_acme(
        &self,
        request: &AcmeIssueRequest,
    ) -> anyhow::Result<AcmeIssueResult> {
        issue_or_renew_certificate(&self.store, request).await
    }

    pub(crate) async fn list(&self) -> anyhow::Result<Vec<CertificateSummary>> {
        let config = load_config_snapshot(self.store.as_ref());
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

        // 证书有效期解析与 LRU 缓存统一收敛在 pem 子模块，未命中条目卸载至阻塞线程池
        let validities = resolve_certificate_validities(&config.certificates).await?;

        Ok(config
            .certificates
            .iter()
            .enumerate()
            .map(|(idx, certificate)| {
                let (validity_start, validity_end) =
                    validities.get(idx).cloned().unwrap_or_default();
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
        if cert.key.expose_secret().trim().is_empty() {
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
            .modify_all_with_mask(
                ChangeMask::TLS,
                Box::new(move |config| {
                    if config
                        .certificates
                        .iter()
                        .any(|item| item.id == validated.id)
                    {
                        return Err(StoreError::Conflict(format!(
                            "证书 ID [{}] 已存在",
                            validated.id
                        ))
                        .into());
                    }
                    config.certificates.push(validated);
                    Ok(())
                }),
            )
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
        // 先确认目标证书存在（不存在优先返回 404），再处理留空私钥继承；
        // 同时记录预校验阶段依赖的旧私钥，并在原子提交时核验未被并发修改。
        let snapshot = load_config_snapshot(self.store.as_ref());
        let existing_cert = snapshot
            .certificates
            .iter()
            .find(|item| item.id == certificate_id)
            .cloned()
            .ok_or_else(|| StoreError::NotFound(format!("未找到要修改的证书: {certificate_id}")))?;
        let expected_existing_key = if cert.key.expose_secret().trim().is_empty() {
            if existing_cert.key.expose_secret().trim().is_empty() {
                return Err(StoreError::Validation(
                    "私钥不能为空:原证书私钥为空且本次未提供私钥".to_string(),
                ));
            }
            cert.key = existing_cert.key.clone();
            Some(existing_cert.key)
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
            .modify_all_with_mask(
                ChangeMask::TLS,
                Box::new(move |config| {
                    let existing = config
                        .certificates
                        .iter_mut()
                        .find(|item| item.id == target_id)
                        .ok_or_else(|| {
                            StoreError::NotFound(format!("未找到要修改的证书: {target_id}"))
                        })?;
                    if let Some(expected_key) = expected_existing_key.as_ref()
                        && existing.key != *expected_key
                    {
                        return Err(StoreError::Conflict(format!(
                            "证书 [{}] 私钥已被其他操作修改，请刷新后重试",
                            target_id
                        ))
                        .into());
                    }
                    *existing = validated;
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功更新证书 [id={}]", cert_id);
        Ok(())
    }

    pub(crate) async fn delete(&self, certificate_id: &str) -> ConfigStoreResult<()> {
        let id = certificate_id.to_string();
        self.store
            .modify_all_with_mask(
                ChangeMask::TLS,
                Box::new(move |config| {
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
                        return Err(
                            StoreError::NotFound(format!("未找到要删除的证书: {id}")).into()
                        );
                    }
                    Ok(())
                }),
            )
            .await?;
        log::info!("成功删除证书 [id={}]", certificate_id);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use std::fs;

    use crate::test_support::cached_file_store;
    use galax_model::{DomainConfig, HttpsMode};
    use jiff::Timestamp;
    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::x509::{X509Builder, X509NameBuilder};
    use tempfile::{TempDir, tempdir};

    use super::*;

    fn generate_self_signed_pem() -> (String, String) {
        let rsa = Rsa::generate(2048).expect("应能生成 RSA 密钥");
        let pkey = PKey::from_rsa(rsa).expect("应能包装 PKey");
        let mut name_builder = X509NameBuilder::new().expect("应能构造 X509NameBuilder");
        name_builder
            .append_entry_by_text("CN", "test.galax.local")
            .expect("应能写入 CN");
        let name = name_builder.build();
        let mut builder = X509Builder::new().expect("应能构造 X509Builder");
        builder.set_version(2).expect("应能设置版本");
        builder.set_subject_name(&name).expect("应能设置 subject");
        builder.set_issuer_name(&name).expect("应能设置 issuer");
        builder.set_pubkey(&pkey).expect("应能设置公钥");
        let not_before = Asn1Time::days_from_now(0).expect("应能设置起始时间");
        let not_after = Asn1Time::days_from_now(30).expect("应能设置截止时间");
        builder
            .set_not_before(&not_before)
            .expect("应能写入起始时间");
        builder.set_not_after(&not_after).expect("应能写入截止时间");
        builder
            .sign(&pkey, MessageDigest::sha256())
            .expect("应能自签名证书");
        let cert_pem = String::from_utf8(builder.build().to_pem().expect("应能导出证书 PEM"))
            .expect("证书 PEM 应为 UTF-8");
        let key_pem = String::from_utf8(pkey.private_key_to_pem_pkcs8().expect("应能导出私钥 PEM"))
            .expect("私钥 PEM 应为 UTF-8");
        (cert_pem, key_pem)
    }

    async fn test_cert_app() -> (TempDir, Arc<dyn ConfigRuntime>, CertificateApplication) {
        let dir = tempdir().expect("临时目录应创建成功");
        let path = dir.path().join("gateway-dynamic.yaml");
        fs::write(&path, "{}\n").expect("测试配置应写入成功");
        let store = cached_file_store(&path).await;
        let app = CertificateApplication::new(store.clone());
        (dir, store, app)
    }

    #[tokio::test]
    async fn certificate_crud_enforces_strict_create_update_and_reference_guard() {
        let (_dir, store, app) = test_cert_app().await;
        let (cert_pem, key_pem) = generate_self_signed_pem();

        // 1. 新建缺少私钥拒绝
        let missing_key = CertificateConfig {
            id: "cert-a".to_string(),
            cert: cert_pem.clone(),
            key: String::new().into(),
        };
        assert!(matches!(
            app.create(missing_key).await,
            Err(StoreError::Validation(_))
        ));

        // 2. 严格创建成功，重名返回 409 Conflict
        let valid = CertificateConfig {
            id: "cert-a".to_string(),
            cert: cert_pem.clone(),
            key: key_pem.into(),
        };
        app.create(valid.clone()).await.expect("新建证书应成功");
        assert!(matches!(
            app.create(valid).await,
            Err(StoreError::Conflict(_))
        ));

        // 3. 轻量名称列表与完整列表均可读取且有效期已解析
        assert_eq!(
            app.list_names().await.expect("读取证书名列表应成功"),
            vec!["cert-a".to_string()]
        );
        let summaries = app.list().await.expect("读取证书列表应成功");
        assert_eq!(summaries.len(), 1);
        assert!(
            summaries[0].validity_start.parse::<Timestamp>().is_ok(),
            "起始有效期应为标准 ISO-8601 UTC 格式，实际: {}",
            summaries[0].validity_start
        );
        assert!(
            summaries[0].validity_end.parse::<Timestamp>().is_ok(),
            "截止有效期应为标准 ISO-8601 UTC 格式，实际: {}",
            summaries[0].validity_end
        );

        // 4. 更新时私钥留空应保留原私钥并校验通过
        let missing_target = CertificateConfig {
            id: "cert-missing".to_string(),
            cert: "invalid".to_string(),
            key: String::new().into(),
        };
        assert!(
            matches!(
                app.update("cert-missing", missing_target).await,
                Err(StoreError::NotFound(_))
            ),
            "目标证书不存在时应返回 404，而非私钥为空 400"
        );
        let keep_key = CertificateConfig {
            id: "cert-a".to_string(),
            cert: cert_pem,
            key: String::new().into(),
        };
        app.update("cert-a", keep_key)
            .await
            .expect("留空私钥更新证书应成功");

        // 5. 被域名引用时禁止删除
        store
            .modify_all(Box::new(|cfg| {
                cfg.domains.push(DomainConfig {
                    host: "tls.example.com".to_string(),
                    https_mode: HttpsMode::On,
                    certificate_id: Some("cert-a".to_string()),
                    client_auth: None,
                });
                Ok(())
            }))
            .await
            .expect("预置绑定域名应成功");
        assert!(matches!(
            app.delete("cert-a").await,
            Err(StoreError::Conflict(_))
        ));
    }
}
