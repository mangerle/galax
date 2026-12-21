//! 独立部署 ACME (RFC 8555 / Let's Encrypt) 证书自动签发与 30 天到期续签引擎。
//!
//! # 设计原理（Why）
//! - 仅在 `galax-console` 控制面执行 ACME 签发与续签，严禁多台数据面节点各自向 CA 发起申请；
//! - 按职责拆分为 `protocol`（RFC 8555 JWS/Nonce/CSR）、`dns_provider`（DNS-01 Webhook）、
//!   `state`（签发互斥守卫与 HTTP-01 TTL 跟踪）与本模块（模型与签发编排）。

mod dns_provider;
mod protocol;
mod state;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openssl::x509::X509;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::pem::asn1_time_to_unix_secs;
use galax_config::{ChangeMask, ConfigRuntime, StoreError};
use galax_model::{CertificateConfig, SecretString};

pub use dns_provider::{DnsChallengeProvider, WebhookDnsProvider};
use protocol::{
    ACME_HTTP_TIMEOUT, AcmeAccountKey, AcmeJwsSession, CHALLENGE_POLL_INTERVAL,
    MAX_CHALLENGE_POLL_ATTEMPTS, fetch_nonce, generate_domain_key_and_csr, require_dir_field,
    shared_acme_http_client, trigger_and_poll_challenge, validate_acme_url,
};
use state::AcmeRuntimeState;

/// 单次 DNS-01 传播等待上限（秒），防恶意参数长期挂起请求。
const MAX_PROPAGATION_WAIT_SECS: u64 = 300;
/// X.509 CN 字段标准最大长度（RFC 5280）。
const MAX_X509_CN_BYTES: usize = 64;
/// 默认提前续签天数阈值（距过期 <= 30 天进入续签窗口）。
pub const DEFAULT_RENEWAL_BEFORE_DAYS: i64 = 30;
/// Let's Encrypt 生产环境 ACME Directory 地址。
pub const LETS_ENCRYPT_PROD_DIRECTORY: &str = "https://acme-v02.api.letsencrypt.org/directory";

/// ACME 验证方式。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AcmeChallengeMethod {
    /// HTTP-01 挑战：通过控制面向全集群数据面下发 `/.well-known/acme-challenge/{token}`。
    Http01,
    /// DNS-01 挑战（支持通配符证书）：通过 Webhook 写入/清理 `_acme-challenge.{domain}` TXT 记录。
    Dns01Webhook {
        webhook_url: String,
        #[serde(default)]
        auth_token: Option<String>,
        #[serde(default = "default_dns_propagation_secs")]
        propagation_wait_secs: u64,
    },
}

fn default_dns_propagation_secs() -> u64 {
    10
}

/// 发起 ACME 证书签发/续签请求载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcmeIssueRequest {
    pub certificate_id: String,
    pub domains: Vec<String>,
    pub email: String,
    #[serde(default)]
    pub directory_url: Option<String>,
    #[serde(default = "default_challenge_method")]
    pub challenge: AcmeChallengeMethod,
}

fn default_challenge_method() -> AcmeChallengeMethod {
    AcmeChallengeMethod::Http01
}

/// 单张证书的到期续签状态评估结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CertificateRenewalStatus {
    pub id: String,
    pub days_until_expiry: Option<i64>,
    pub needs_renewal: bool,
    pub threshold_days: i64,
}

/// ACME 签发结果摘要。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AcmeIssueResult {
    pub certificate_id: String,
    pub domains: Vec<String>,
    pub days_until_expiry: Option<i64>,
}

/// 计算单张 PEM 证书距离过期的剩余天数（负数表示已过期）。
pub fn certificate_days_until_expiry(cert_pem: &str) -> Option<i64> {
    let x509 = X509::from_pem(cert_pem.as_bytes()).ok()?;
    let expire_secs = asn1_time_to_unix_secs(x509.not_after())?;
    let now_secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(expire_secs.saturating_sub(now_secs) / 86_400)
}

/// 批量评估全部证书是否进入续签窗口（默认距过期 <= 30 天）。
pub fn evaluate_certificate_renewals(
    certs: &[CertificateConfig],
    threshold_days: i64,
) -> Vec<CertificateRenewalStatus> {
    certs
        .iter()
        .map(|c| {
            let days = certificate_days_until_expiry(&c.cert);
            let needs_renewal = days.is_some_and(|d| d <= threshold_days);
            CertificateRenewalStatus {
                id: c.id.clone(),
                days_until_expiry: days,
                needs_renewal,
                threshold_days,
            }
        })
        .collect()
}

/// 执行一次完整的 RFC 8555 ACME 证书签发/续签流程，并热写入配置仓库。
pub async fn issue_or_renew_certificate(
    store: &Arc<dyn ConfigRuntime>,
    req: &AcmeIssueRequest,
) -> anyhow::Result<AcmeIssueResult> {
    validate_issue_request(req).await?;
    let runtime_state = AcmeRuntimeState::global();
    let _issue_guard = runtime_state.acquire_issue_guard(req.certificate_id.trim())?;
    prune_expired_http01_challenges(store, runtime_state).await;

    let directory_url = req
        .directory_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(LETS_ENCRYPT_PROD_DIRECTORY);
    validate_acme_url(directory_url, "ACME Directory").await?;

    let client = shared_acme_http_client()?;
    let dir: Value = tokio::time::timeout(ACME_HTTP_TIMEOUT, client.get(directory_url).send())
        .await
        .map_err(|_| anyhow::anyhow!("拉取 ACME Directory 超时 [{directory_url}]"))?
        .map_err(|err| anyhow::anyhow!("拉取 ACME Directory 失败 [{directory_url}]: {err}"))?
        .error_for_status()
        .map_err(|err| anyhow::anyhow!("ACME Directory 返回异常状态: {err}"))?
        .json()
        .await
        .map_err(|err| anyhow::anyhow!("解析 ACME Directory JSON 失败: {err}"))?;

    let new_nonce_url = require_dir_field(&dir, "newNonce")?;
    let new_account_url = require_dir_field(&dir, "newAccount")?;
    let new_order_url = require_dir_field(&dir, "newOrder")?;
    validate_acme_url(&new_nonce_url, "ACME newNonce").await?;
    validate_acme_url(&new_account_url, "ACME newAccount").await?;
    validate_acme_url(&new_order_url, "ACME newOrder").await?;

    // 1. 生成账户密钥并初始化 JWS 会话
    let acct = tokio::task::spawn_blocking(AcmeAccountKey::generate)
        .await
        .map_err(|err| anyhow::anyhow!("ACME 账户密钥生成任务异常: {err}"))??;
    let nonce = fetch_nonce(client, &new_nonce_url).await?;
    let mut session = AcmeJwsSession {
        client,
        acct: &acct,
        new_nonce_url: &new_nonce_url,
        kid: None,
        nonce,
    };

    // 2. 注册/复用 ACME 账户
    let acct_payload = json!({
        "termsOfServiceAgreed": true,
        "contact": [format!("mailto:{}", req.email.trim())]
    });
    let (acct_headers, _acct_body) = session
        .post_jws(&new_account_url, Some(&acct_payload))
        .await?;
    let kid = acct_headers
        .get("location")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow::anyhow!("ACME newAccount 响应缺少 Location (KID) 头"))?
        .to_string();
    session.kid = Some(kid);

    // 3. 创建证书订单并校验回调 URL
    let identifiers: Vec<Value> = req
        .domains
        .iter()
        .map(|d| json!({ "type": "dns", "value": d.trim() }))
        .collect();
    let (order_headers, order_body) = session
        .post_jws(&new_order_url, Some(&json!({ "identifiers": identifiers })))
        .await?;
    let order_url = order_headers
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let finalize_url = order_body
        .get("finalize")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("ACME newOrder 响应缺少 finalize 地址"))?
        .to_string();
    validate_acme_url(&finalize_url, "ACME finalize").await?;
    if let Some(ref o_url) = order_url {
        validate_acme_url(o_url, "ACME order").await?;
    }
    let authz_urls: Vec<String> = order_body
        .get("authorizations")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    for url in &authz_urls {
        validate_acme_url(url, "ACME authorization").await?;
    }

    // 4. 完成全部域名挑战校验
    complete_authorization_challenges(
        store,
        runtime_state,
        &mut session,
        &authz_urls,
        &req.challenge,
    )
    .await?;

    // 5. 生成 CSR、提交 finalize 并下载 PEM 证书链
    let (domain_key_pem, cert_pem) = finalize_and_download_cert(
        &mut session,
        &req.domains,
        &finalize_url,
        order_url.as_deref(),
    )
    .await?;

    // 6. 原子写入配置仓库并推送全集群数据面
    persist_issued_certificate(store, req.certificate_id.trim(), &cert_pem, domain_key_pem).await?;

    Ok(AcmeIssueResult {
        certificate_id: req.certificate_id.trim().to_string(),
        domains: req.domains.clone(),
        days_until_expiry: certificate_days_until_expiry(&cert_pem),
    })
}

async fn complete_authorization_challenges(
    store: &Arc<dyn ConfigRuntime>,
    runtime_state: &AcmeRuntimeState,
    session: &mut AcmeJwsSession<'_>,
    authz_urls: &[String],
    challenge_method: &AcmeChallengeMethod,
) -> anyhow::Result<()> {
    for authz_url in authz_urls {
        let (_h, authz) = session.post_jws(authz_url, None).await?;
        if authz.get("status").and_then(|v| v.as_str()) == Some("valid") {
            continue;
        }
        let domain = authz
            .get("identifier")
            .and_then(|i| i.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let want_type = match challenge_method {
            AcmeChallengeMethod::Http01 => "http-01",
            AcmeChallengeMethod::Dns01Webhook { .. } => "dns-01",
        };
        let chal = authz
            .get("challenges")
            .and_then(|c| c.as_array())
            .and_then(|arr| {
                arr.iter()
                    .find(|item| item.get("type").and_then(|t| t.as_str()) == Some(want_type))
            })
            .ok_or_else(|| anyhow::anyhow!("ACME 授权 [{domain}] 未提供 [{want_type}] 类型挑战"))?;
        let token = chal
            .get("token")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("ACME 挑战缺少 token"))?
            .to_string();
        let chal_url = chal
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("ACME 挑战缺少 url"))?
            .to_string();
        validate_acme_url(&chal_url, "ACME challenge").await?;
        let key_auth = format!("{token}.{}", session.acct.jwk_thumbprint);

        match challenge_method {
            AcmeChallengeMethod::Http01 => {
                set_http01_challenge(store, runtime_state, &token, Some(&key_auth)).await?;
                let res = trigger_and_poll_challenge(session, &chal_url, authz_url).await;
                if let Err(err) = set_http01_challenge(store, runtime_state, &token, None).await {
                    log::warn!(
                        "清理 ACME HTTP-01 挑战 token [{token}] 失败（将由 TTL 清扫）: {err}"
                    );
                }
                res?;
            }
            AcmeChallengeMethod::Dns01Webhook {
                webhook_url,
                auth_token,
                propagation_wait_secs,
            } => {
                let txt_value = URL_SAFE_NO_PAD.encode(Sha256::digest(key_auth.as_bytes()));
                let provider = WebhookDnsProvider::new(webhook_url.clone(), auth_token.clone());
                provider.present_txt(&domain, &txt_value).await?;
                if *propagation_wait_secs > 0 {
                    tokio::time::sleep(Duration::from_secs(*propagation_wait_secs)).await;
                }
                let res = trigger_and_poll_challenge(session, &chal_url, authz_url).await;
                let _ = provider.cleanup_txt(&domain, &txt_value).await;
                res?;
            }
        }
    }
    Ok(())
}

async fn finalize_and_download_cert(
    session: &mut AcmeJwsSession<'_>,
    domains: &[String],
    finalize_url: &str,
    order_url: Option<&str>,
) -> anyhow::Result<(String, String)> {
    let domains_for_csr = domains.to_vec();
    let (domain_key_pem, csr_der) =
        tokio::task::spawn_blocking(move || generate_domain_key_and_csr(&domains_for_csr))
            .await
            .map_err(|err| anyhow::anyhow!("ACME CSR 生成任务异常: {err}"))??;
    let finalize_payload = json!({ "csr": URL_SAFE_NO_PAD.encode(&csr_der) });
    let (_h, mut final_order) = session
        .post_jws(finalize_url, Some(&finalize_payload))
        .await?;

    for _ in 0..MAX_CHALLENGE_POLL_ATTEMPTS {
        if final_order.get("status").and_then(|v| v.as_str()) == Some("invalid") {
            anyhow::bail!("ACME 订单状态变为 invalid: {final_order}");
        }
        if final_order
            .get("certificate")
            .and_then(|v| v.as_str())
            .is_some()
        {
            break;
        }
        let Some(o_url) = order_url else {
            break;
        };
        tokio::time::sleep(CHALLENGE_POLL_INTERVAL).await;
        let (_h, polled) = session.post_jws(o_url, None).await?;
        final_order = polled;
    }

    let cert_url = final_order
        .get("certificate")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("ACME 订单签发完成但未返回 certificate 下载地址"))?;
    validate_acme_url(cert_url, "ACME certificate").await?;
    let cert_pem = session.download_certificate_pem(cert_url).await?;
    Ok((domain_key_pem, cert_pem))
}

async fn persist_issued_certificate(
    store: &Arc<dyn ConfigRuntime>,
    cert_id: &str,
    cert_pem: &str,
    domain_key_pem: String,
) -> anyhow::Result<()> {
    let cert_id_owned = cert_id.to_string();
    let cert_pem_owned = cert_pem.to_string();
    store
        .modify_all_with_mask(
            ChangeMask::TLS,
            Box::new(move |cfg| {
                let updated = CertificateConfig {
                    id: cert_id_owned.clone(),
                    cert: cert_pem_owned.clone(),
                    key: SecretString::from(domain_key_pem.clone()),
                };
                if let Some(slot) = cfg.certificates.iter_mut().find(|c| c.id == cert_id_owned) {
                    *slot = updated;
                } else {
                    cfg.certificates.push(updated);
                }
                Ok(())
            }),
        )
        .await
        .map_err(|err| anyhow::anyhow!("将 ACME 签发证书写入配置仓库失败: {err}"))
}

async fn validate_issue_request(req: &AcmeIssueRequest) -> anyhow::Result<()> {
    if req.certificate_id.trim().is_empty() {
        anyhow::bail!("ACME certificateId 不能为空");
    }
    if req.domains.is_empty() || req.domains.iter().any(|d| d.trim().is_empty()) {
        anyhow::bail!("ACME domains 不能为空且不得包含空域名");
    }
    if req.domains[0].trim().len() > MAX_X509_CN_BYTES {
        anyhow::bail!("主域名长度超过 X.509 CN 上限 ({MAX_X509_CN_BYTES} 字节)");
    }
    if req.email.trim().is_empty() || !req.email.contains('@') {
        anyhow::bail!("ACME email 格式非法");
    }
    match &req.challenge {
        AcmeChallengeMethod::Http01 if req.domains.iter().any(|d| d.contains('*')) => {
            anyhow::bail!("通配符域名证书必须使用 dns-01-webhook 挑战方式，HTTP-01 不支持通配符");
        }
        AcmeChallengeMethod::Dns01Webhook {
            webhook_url,
            propagation_wait_secs,
            ..
        } => {
            validate_acme_url(webhook_url, "DNS-01 Webhook").await?;
            if *propagation_wait_secs > MAX_PROPAGATION_WAIT_SECS {
                anyhow::bail!("DNS-01 传播等待时间不能超过 {MAX_PROPAGATION_WAIT_SECS} 秒");
            }
        }
        AcmeChallengeMethod::Http01 => {}
    }
    Ok(())
}

async fn set_http01_challenge(
    store: &Arc<dyn ConfigRuntime>,
    runtime_state: &AcmeRuntimeState,
    token: &str,
    key_auth: Option<&str>,
) -> anyhow::Result<()> {
    let token_owned = token.to_string();
    let val_owned = key_auth.map(ToString::to_string);
    runtime_state.track_http01_deadline(&token_owned, val_owned.is_some());
    store
        .modify_all_with_mask(
            ChangeMask::TLS,
            Box::new(move |cfg| {
                match &val_owned {
                    Some(v) => {
                        cfg.acme_http_challenges
                            .insert(token_owned.clone(), v.clone());
                    }
                    None => {
                        cfg.acme_http_challenges.remove(&token_owned);
                    }
                }
                Ok(())
            }),
        )
        .await
        .map_err(|err: StoreError| anyhow::anyhow!("更新 ACME HTTP-01 挑战表失败: {err}"))?;
    Ok(())
}

/// 清扫已超过 TTL 的历史残留 HTTP-01 挑战 token；无过期项时不触发配置写入。
async fn prune_expired_http01_challenges(
    store: &Arc<dyn ConfigRuntime>,
    runtime_state: &AcmeRuntimeState,
) {
    let expired = runtime_state.drain_expired_http01(SystemTime::now());
    if expired.is_empty() {
        return;
    }
    if let Err(err) = store
        .modify_all_with_mask(
            ChangeMask::TLS,
            Box::new(move |cfg| {
                for token in &expired {
                    cfg.acme_http_challenges.remove(token);
                }
                Ok(())
            }),
        )
        .await
    {
        log::warn!("清扫过期 ACME HTTP-01 挑战 token 失败: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::protocol::{
        AcmeAccountKey, build_jws_body, generate_domain_key_and_csr, is_bad_nonce_response,
    };
    use super::*;

    #[test]
    fn account_key_jws_and_csr_generation_succeed() {
        let acct = AcmeAccountKey::generate().expect("生成 ACME 账户密钥应成功");
        assert!(!acct.jwk_thumbprint.is_empty());
        let jws = build_jws_body(
            "https://acme.test/order",
            &acct,
            None,
            "nonce-1",
            Some(&json!({"ok": true})),
        )
        .expect("构造 JWS 应成功");
        assert!(jws.get("signature").and_then(|v| v.as_str()).is_some());

        let (key_pem, csr_der) = generate_domain_key_and_csr(&[
            "api.example.com".to_string(),
            "www.example.com".to_string(),
        ])
        .expect("生成域名私钥与 CSR 应成功");
        assert!(key_pem.contains("BEGIN PRIVATE KEY"));
        assert!(!csr_der.is_empty());
    }

    #[tokio::test]
    async fn http01_rejects_wildcard_domains_and_requires_dns01() {
        let req = AcmeIssueRequest {
            certificate_id: "wild".to_string(),
            domains: vec!["*.example.com".to_string()],
            email: "ops@example.com".to_string(),
            directory_url: None,
            challenge: AcmeChallengeMethod::Http01,
        };
        assert!(validate_issue_request(&req).await.is_err());

        let dns_req = AcmeIssueRequest {
            challenge: AcmeChallengeMethod::Dns01Webhook {
                webhook_url: "https://dns.internal/acme".to_string(),
                auth_token: None,
                propagation_wait_secs: 5,
            },
            ..req
        };
        assert!(validate_issue_request(&dns_req).await.is_ok());
    }

    #[test]
    fn detects_rfc8555_bad_nonce_error_type() {
        let bad = r#"{"type":"urn:ietf:params:acme:error:badNonce","detail":"JWS has an invalid anti-replay nonce"}"#;
        let other = r#"{"type":"urn:ietf:params:acme:error:rateLimited","detail":"too many"}"#;
        assert!(is_bad_nonce_response(bad));
        assert!(!is_bad_nonce_response(other));
        assert!(!is_bad_nonce_response("not json"));
    }

    #[test]
    fn runtime_state_enforces_issue_exclusivity_and_prunes_expired_tokens() {
        let state = AcmeRuntimeState::default();
        let guard = state.acquire_issue_guard("cert-1").expect("首次加锁应成功");
        assert!(
            state.acquire_issue_guard("cert-1").is_err(),
            "同一证书并发签发必须被互斥拒绝"
        );
        drop(guard);
        assert!(
            state.acquire_issue_guard("cert-1").is_ok(),
            "RAII 守卫释放后应允许再次签发"
        );

        state.track_http01_deadline("tok-a", true);
        let future = SystemTime::now() + state::HTTP01_CHALLENGE_TTL + Duration::from_secs(1);
        let expired = state.drain_expired_http01(future);
        assert_eq!(expired, vec!["tok-a".to_string()]);
    }
}
