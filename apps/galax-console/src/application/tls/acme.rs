//! 独立部署 ACME (RFC 8555 / Let's Encrypt) 证书自动签发与 30 天到期续签引擎。
//!
//! # 设计原理（Why）
//! - 仅在 `galax-console` 控制面执行 ACME 签发与续签，严禁多台数据面节点各自向 CA 发起申请，
//!   从架构上杜绝并发触发 Let's Encrypt 限频与挑战覆盖冲突；
//! - 复用工作区已有的 `openssl`（ECDSA P-256 账户密钥、ES256 JWS 签名、X.509 CSR 与有效期解析）
//!   与 `reqwest`（全局单例连接池），零新增重型加密依赖；
//! - HTTP-01 挑战通过 `ConfigRuntime` 下发至 `runtime.acme_http_challenges`，由数据面最前端直接短路响应；
//!   DNS-01 挑战通过 [`DnsChallengeProvider`] 抽象支持通配符证书与通用 Webhook 对接云厂商 DNS；
//! - 签发成功后原子更新 `CertificateConfig` 并借助 `ChangeMask::TLS` 毫秒级热推送给全集群数据面。

use std::collections::HashSet;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use reqwest::redirect::Policy;
use reqwest::{Client, Url};

/// 单次 DNS-01 传播等待上限（秒），防恶意参数长期挂起请求。
const MAX_PROPAGATION_WAIT_SECS: u64 = 300;
/// X.509 CN 字段标准最大长度（RFC 5280）。
const MAX_X509_CN_BYTES: usize = 64;

/// 进程级按 `certificate_id` 的签发互斥集合（RAII 守卫 Drop 自动释放）。
fn inflight_cert_issues() -> &'static Mutex<HashSet<String>> {
    static SET: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

struct CertIssueGuard(String);

impl CertIssueGuard {
    fn acquire(cert_id: &str) -> anyhow::Result<Self> {
        let mut guard = inflight_cert_issues().lock();
        if !guard.insert(cert_id.to_string()) {
            anyhow::bail!("证书 [{cert_id}] 正在签发或续签中，请勿并发重复提交");
        }
        Ok(Self(cert_id.to_string()))
    }
}

impl Drop for CertIssueGuard {
    fn drop(&mut self) {
        inflight_cert_issues().lock().remove(&self.0);
    }
}

/// 校验 ACME 与 Webhook 出站 URL：强制 HTTPS（允许本机回环 HTTP 供本地测试），禁用 userinfo 与云元数据地址。
fn validate_acme_url(raw: &str, label: &str) -> anyhow::Result<()> {
    let parsed =
        Url::parse(raw.trim()).map_err(|err| anyhow::anyhow!("{label} URL 非法: {err}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("{label} URL 禁止包含 userinfo 凭据");
    }
    let Some(host) = parsed.host_str() else {
        anyhow::bail!("{label} URL 缺少主机名");
    };
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    let is_loopback = clean_host.eq_ignore_ascii_case("localhost")
        || clean_host
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        other => {
            anyhow::bail!("{label} 仅允许 HTTPS 协议（本地测试回环地址除外），当前协议: {other}");
        }
    }
    if let Ok(ip) = clean_host.parse::<IpAddr>() {
        let forbidden = match ip {
            IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_multicast(),
            IpAddr::V6(v6) => {
                v6.is_unicast_link_local()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || v6.to_ipv4_mapped().is_some_and(|m| m.is_link_local())
            }
        };
        if forbidden {
            anyhow::bail!("{label} 禁止指向链路本地/云元数据/未指定地址: {ip}");
        }
    }
    Ok(())
}

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openssl::asn1::Asn1Time;
use openssl::bn::BigNumContext;
use openssl::ec::{EcGroup, EcKey};
use openssl::ecdsa::EcdsaSig;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::stack::Stack;
use openssl::x509::extension::SubjectAlternativeName;
use openssl::x509::{X509, X509NameBuilder, X509ReqBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use galax_config::{ChangeMask, ConfigRuntime, StoreError};
use galax_model::{CertificateConfig, SecretString};

/// 默认提前续签天数阈值（距过期 <= 30 天进入续签窗口）。
pub const DEFAULT_RENEWAL_BEFORE_DAYS: i64 = 30;
/// Let's Encrypt 生产环境 ACME Directory 地址。
pub const LETS_ENCRYPT_PROD_DIRECTORY: &str = "https://acme-v02.api.letsencrypt.org/directory";
/// ACME 单次 HTTP 请求超时。
const ACME_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// 挑战状态轮询最大次数与间隔。
const MAX_CHALLENGE_POLL_ATTEMPTS: usize = 30;
const CHALLENGE_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// ACME 验证方式。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AcmeChallengeMethod {
    /// HTTP-01 挑战：通过控制面向全集群数据面下发 `/.well-known/acme-challenge/{token}`。
    Http01,
    /// DNS-01 挑战（支持通配符证书）：通过 Webhook 写入/清理 `_acme-challenge.{domain}` TXT 记录。
    Dns01Webhook {
        /// Webhook 接口地址（POST 写入 TXT 记录，DELETE 清理 TXT 记录）。
        webhook_url: String,
        /// 可选 Bearer 鉴权令牌。
        #[serde(default)]
        auth_token: Option<String>,
        /// TXT 写入后等待 DNS 传播的秒数（默认 10 秒）。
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
    /// 目标证书 ID（已存在则原地热更新续签，不存在则新建）。
    pub certificate_id: String,
    /// 待签发域名列表（如 `["api.example.com"]` 或 DNS-01 通配符 `["*.example.com"]`）。
    pub domains: Vec<String>,
    /// 联系人邮箱（用于 ACME 账户注册）。
    pub email: String,
    /// ACME Directory URL（留空默认 Let's Encrypt 生产环境）。
    #[serde(default)]
    pub directory_url: Option<String>,
    /// 挑战验证方式（默认 HTTP-01）。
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

/// DNS-01 挑战记录提供商抽象（可按需扩展阿里云/Cloudflare/Route53 等原生实现）。
#[async_trait]
pub trait DnsChallengeProvider: Send + Sync {
    /// 写入 `_acme-challenge.{domain}` TXT 记录。
    async fn present_txt(&self, domain: &str, txt_value: &str) -> anyhow::Result<()>;
    /// 清理 `_acme-challenge.{domain}` TXT 记录。
    async fn cleanup_txt(&self, domain: &str, txt_value: &str) -> anyhow::Result<()>;
}

/// 通用 Webhook DNS-01 提供商。
pub struct WebhookDnsProvider {
    webhook_url: String,
    auth_token: Option<String>,
}

impl WebhookDnsProvider {
    pub fn new(webhook_url: String, auth_token: Option<String>) -> Self {
        Self {
            webhook_url,
            auth_token,
        }
    }
}

#[async_trait]
impl DnsChallengeProvider for WebhookDnsProvider {
    async fn present_txt(&self, domain: &str, txt_value: &str) -> anyhow::Result<()> {
        let client = shared_acme_http_client()?;
        let record_name = format!("_acme-challenge.{}", domain.trim_start_matches("*."));
        let mut req = client.post(&self.webhook_url).json(&json!({
            "action": "present",
            "domain": domain,
            "recordName": record_name,
            "recordType": "TXT",
            "value": txt_value,
        }));
        if let Some(tok) = self.auth_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        let resp = tokio::time::timeout(ACME_HTTP_TIMEOUT, req.send())
            .await
            .map_err(|_| anyhow::anyhow!("调用 DNS-01 Webhook 写入记录超时"))?
            .map_err(|err| anyhow::anyhow!("调用 DNS-01 Webhook 写入记录失败: {err}"))?;
        if !resp.status().is_success() {
            anyhow::bail!(
                "DNS-01 Webhook 写入 TXT 记录返回异常状态码 {}",
                resp.status()
            );
        }
        Ok(())
    }

    async fn cleanup_txt(&self, domain: &str, txt_value: &str) -> anyhow::Result<()> {
        let client = shared_acme_http_client()?;
        let record_name = format!("_acme-challenge.{}", domain.trim_start_matches("*."));
        let mut req = client.delete(&self.webhook_url).json(&json!({
            "action": "cleanup",
            "domain": domain,
            "recordName": record_name,
            "recordType": "TXT",
            "value": txt_value,
        }));
        if let Some(tok) = self.auth_token.as_deref().filter(|s| !s.is_empty()) {
            req = req.bearer_auth(tok);
        }
        match tokio::time::timeout(ACME_HTTP_TIMEOUT, req.send()).await {
            Ok(Ok(resp)) if !resp.status().is_success() => {
                log::warn!(
                    "DNS-01 Webhook 清理 TXT 记录返回异常状态码 {} [domain={domain}]",
                    resp.status()
                );
            }
            Ok(Err(err)) => {
                log::warn!("DNS-01 Webhook 清理 TXT 记录失败 [domain={domain}]: {err}");
            }
            Err(_) => {
                log::warn!("DNS-01 Webhook 清理 TXT 记录超时 [domain={domain}]");
            }
            Ok(Ok(_)) => {}
        }
        Ok(())
    }
}

/// 计算单张 PEM 证书距离过期的剩余天数（负数表示已过期）。
pub fn certificate_days_until_expiry(cert_pem: &str) -> Option<i64> {
    let x509 = X509::from_pem(cert_pem.as_bytes()).ok()?;
    let epoch = Asn1Time::from_unix(0).ok()?;
    let diff = epoch.diff(x509.not_after()).ok()?;
    let expire_secs = i64::from(diff.days)
        .saturating_mul(86_400)
        .saturating_add(i64::from(diff.secs));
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
    validate_issue_request(req)?;
    let _issue_guard = CertIssueGuard::acquire(req.certificate_id.trim())?;
    let directory_url = req
        .directory_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(LETS_ENCRYPT_PROD_DIRECTORY);
    validate_acme_url(directory_url, "ACME Directory")?;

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
    validate_acme_url(&new_nonce_url, "ACME newNonce")?;
    validate_acme_url(&new_account_url, "ACME newAccount")?;
    validate_acme_url(&new_order_url, "ACME newOrder")?;

    // 1. 在阻塞线程池生成 ECDSA P-256 账户密钥与 JWK 摘要（RFC 7638）
    let acct = tokio::task::spawn_blocking(AcmeAccountKey::generate)
        .await
        .map_err(|err| anyhow::anyhow!("ACME 账户密钥生成任务异常: {err}"))??;
    let mut nonce = fetch_nonce(client, &new_nonce_url).await?;

    // 2. 注册/复用 ACME 账户
    let acct_payload = json!({
        "termsOfServiceAgreed": true,
        "contact": [format!("mailto:{}", req.email.trim())]
    });
    let (acct_headers, _acct_body, next_nonce) = post_jws(
        client,
        &new_account_url,
        &acct,
        None,
        &nonce,
        Some(&acct_payload),
    )
    .await?;
    nonce = next_nonce.unwrap_or(nonce);
    let kid = acct_headers
        .get("location")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow::anyhow!("ACME newAccount 响应缺少 Location (KID) 头"))?
        .to_string();

    // 3. 创建证书订单
    let identifiers: Vec<Value> = req
        .domains
        .iter()
        .map(|d| json!({ "type": "dns", "value": d.trim() }))
        .collect();
    let order_payload = json!({ "identifiers": identifiers });
    let (order_headers, order_body, next_nonce) = post_jws(
        client,
        &new_order_url,
        &acct,
        Some(&kid),
        &nonce,
        Some(&order_payload),
    )
    .await?;
    nonce = next_nonce.unwrap_or(nonce);
    let order_url = order_headers
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let finalize_url = order_body
        .get("finalize")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("ACME newOrder 响应缺少 finalize 地址"))?
        .to_string();
    validate_acme_url(&finalize_url, "ACME finalize")?;
    if let Some(ref o_url) = order_url {
        validate_acme_url(o_url, "ACME order")?;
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
        validate_acme_url(url, "ACME authorization")?;
    }

    // 4. 逐域名完成 HTTP-01 或 DNS-01 挑战校验
    for authz_url in &authz_urls {
        let (_h, authz, next_nonce) =
            post_jws(client, authz_url, &acct, Some(&kid), &nonce, None).await?;
        nonce = next_nonce.unwrap_or(nonce);
        if authz.get("status").and_then(|v| v.as_str()) == Some("valid") {
            continue;
        }
        let domain = authz
            .get("identifier")
            .and_then(|i| i.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let want_type = match req.challenge {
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
        validate_acme_url(&chal_url, "ACME challenge")?;
        let key_auth = format!("{token}.{}", acct.jwk_thumbprint);

        match &req.challenge {
            AcmeChallengeMethod::Http01 => {
                set_http01_challenge(store, &token, Some(&key_auth)).await?;
                let res = trigger_and_poll_challenge(
                    client, &acct, &kid, &mut nonce, &chal_url, authz_url,
                )
                .await;
                let _ = set_http01_challenge(store, &token, None).await;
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
                let res = trigger_and_poll_challenge(
                    client, &acct, &kid, &mut nonce, &chal_url, authz_url,
                )
                .await;
                let _ = provider.cleanup_txt(&domain, &txt_value).await;
                res?;
            }
        }
    }

    // 5. 在阻塞线程池生成域名私钥与 DER CSR 并提交 finalize
    let domains_for_csr = req.domains.clone();
    let (domain_key_pem, csr_der) =
        tokio::task::spawn_blocking(move || generate_domain_key_and_csr(&domains_for_csr))
            .await
            .map_err(|err| anyhow::anyhow!("ACME CSR 生成任务异常: {err}"))??;
    let finalize_payload = json!({ "csr": URL_SAFE_NO_PAD.encode(&csr_der) });
    let (_h, mut final_order, next_nonce) = post_jws(
        client,
        &finalize_url,
        &acct,
        Some(&kid),
        &nonce,
        Some(&finalize_payload),
    )
    .await?;
    nonce = next_nonce.unwrap_or(nonce);

    // 轮询等待订单状态变为 valid 并获取 certificate 下载地址（invalid 立即早退）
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
        let Some(ref o_url) = order_url else {
            break;
        };
        tokio::time::sleep(CHALLENGE_POLL_INTERVAL).await;
        let (_h, polled, next_nonce) =
            post_jws(client, o_url, &acct, Some(&kid), &nonce, None).await?;
        nonce = next_nonce.unwrap_or(nonce);
        final_order = polled;
    }

    let cert_url = final_order
        .get("certificate")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("ACME 订单签发完成但未返回 certificate 下载地址"))?;
    validate_acme_url(cert_url, "ACME certificate")?;
    let cert_pem = download_certificate_pem(client, cert_url, &acct, &kid, &nonce).await?;

    // 6. 原子写入/更新 CertificateConfig，借助 ChangeMask::TLS 毫秒级热推送全集群数据面
    let cert_id = req.certificate_id.trim().to_string();
    let cert_pem_cloned = cert_pem.clone();
    store
        .modify_all_with_mask(
            ChangeMask::TLS,
            Box::new(move |cfg| {
                let updated = CertificateConfig {
                    id: cert_id.clone(),
                    cert: cert_pem_cloned.clone(),
                    key: SecretString::from(domain_key_pem.clone()),
                };
                if let Some(slot) = cfg.certificates.iter_mut().find(|c| c.id == cert_id) {
                    *slot = updated;
                } else {
                    cfg.certificates.push(updated);
                }
                Ok(())
            }),
        )
        .await
        .map_err(|err| anyhow::anyhow!("将 ACME 签发证书写入配置仓库失败: {err}"))?;

    Ok(AcmeIssueResult {
        certificate_id: req.certificate_id.trim().to_string(),
        domains: req.domains.clone(),
        days_until_expiry: certificate_days_until_expiry(&cert_pem),
    })
}

fn validate_issue_request(req: &AcmeIssueRequest) -> anyhow::Result<()> {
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
            validate_acme_url(webhook_url, "DNS-01 Webhook")?;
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
    token: &str,
    key_auth: Option<&str>,
) -> anyhow::Result<()> {
    let token_owned = token.to_string();
    let val_owned = key_auth.map(ToString::to_string);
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

async fn trigger_and_poll_challenge(
    client: &Client,
    acct: &AcmeAccountKey,
    kid: &str,
    nonce: &mut String,
    chal_url: &str,
    authz_url: &str,
) -> anyhow::Result<()> {
    let empty_obj = json!({});
    let (_h, _body, next_nonce) =
        post_jws(client, chal_url, acct, Some(kid), nonce, Some(&empty_obj)).await?;
    if let Some(n) = next_nonce {
        *nonce = n;
    }

    for _ in 0..MAX_CHALLENGE_POLL_ATTEMPTS {
        let (_h, authz, next_nonce) =
            post_jws(client, authz_url, acct, Some(kid), nonce, None).await?;
        if let Some(n) = next_nonce {
            *nonce = n;
        }
        match authz.get("status").and_then(|v| v.as_str()) {
            Some("valid") => return Ok(()),
            Some("invalid") => {
                anyhow::bail!("ACME 挑战校验失败 (invalid): {authz}");
            }
            _ => tokio::time::sleep(CHALLENGE_POLL_INTERVAL).await,
        }
    }
    anyhow::bail!("ACME 挑战校验轮询超时")
}

fn shared_acme_http_client() -> anyhow::Result<&'static Client> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(ACME_HTTP_TIMEOUT)
                .user_agent("galax-console-acme/1.0")
                .build()
                .map_err(|err| format!("{err:#}"))
        })
        .as_ref()
        .map_err(|msg| anyhow::anyhow!("初始化 ACME HTTP 客户端失败: {msg}"))
}

fn require_dir_field(dir: &Value, key: &str) -> anyhow::Result<String> {
    dir.get(key)
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .ok_or_else(|| anyhow::anyhow!("ACME Directory 缺少 [{key}] 字段"))
}

async fn fetch_nonce(client: &Client, new_nonce_url: &str) -> anyhow::Result<String> {
    let resp = tokio::time::timeout(ACME_HTTP_TIMEOUT, client.head(new_nonce_url).send())
        .await
        .map_err(|_| anyhow::anyhow!("获取 ACME Replay-Nonce 超时"))?
        .map_err(|err| anyhow::anyhow!("获取 ACME Replay-Nonce 失败: {err}"))?;
    resp.headers()
        .get("replay-nonce")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
        .ok_or_else(|| anyhow::anyhow!("ACME newNonce 响应缺少 Replay-Nonce 头"))
}

struct AcmeAccountKey {
    ec_key: EcKey<Private>,
    jwk: Value,
    jwk_thumbprint: String,
}

impl AcmeAccountKey {
    fn generate() -> anyhow::Result<Self> {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)
            .map_err(|err| anyhow::anyhow!("创建 P-256 椭圆曲线失败: {err}"))?;
        let ec_key = EcKey::generate(&group)
            .map_err(|err| anyhow::anyhow!("生成 ACME 账户密钥失败: {err}"))?;
        let mut ctx = BigNumContext::new()
            .map_err(|err| anyhow::anyhow!("创建 BigNumContext 失败: {err}"))?;
        let mut x = openssl::bn::BigNum::new()?;
        let mut y = openssl::bn::BigNum::new()?;
        ec_key
            .public_key()
            .affine_coordinates_gfp(&group, &mut x, &mut y, &mut ctx)?;
        let x_b64 = URL_SAFE_NO_PAD.encode(x.to_vec_padded(32)?);
        let y_b64 = URL_SAFE_NO_PAD.encode(y.to_vec_padded(32)?);

        // RFC 7638 规范：JWK 成员按字典序排列无空格序列化后求 SHA-256
        let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x_b64}","y":"{y_b64}"}}"#);
        let jwk_thumbprint = URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()));
        let jwk = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": x_b64,
            "y": y_b64
        });
        Ok(Self {
            ec_key,
            jwk,
            jwk_thumbprint,
        })
    }

    fn sign_es256(&self, signing_input: &[u8]) -> anyhow::Result<String> {
        let digest = Sha256::digest(signing_input);
        let sig = EcdsaSig::sign(&digest, &self.ec_key)
            .map_err(|err| anyhow::anyhow!("ACME ES256 JWS 签名失败: {err}"))?;
        let mut raw = Vec::with_capacity(64);
        raw.extend_from_slice(&sig.r().to_vec_padded(32)?);
        raw.extend_from_slice(&sig.s().to_vec_padded(32)?);
        Ok(URL_SAFE_NO_PAD.encode(raw))
    }
}

fn build_jws_body(
    url: &str,
    acct: &AcmeAccountKey,
    kid: Option<&str>,
    nonce: &str,
    payload: Option<&Value>,
) -> anyhow::Result<Value> {
    let protected = match kid {
        Some(k) => json!({ "alg": "ES256", "kid": k, "nonce": nonce, "url": url }),
        None => json!({ "alg": "ES256", "jwk": acct.jwk, "nonce": nonce, "url": url }),
    };
    let protected_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&protected)?);
    let payload_b64 = match payload {
        Some(p) => URL_SAFE_NO_PAD.encode(serde_json::to_vec(p)?),
        None => String::new(), // POST-as-GET
    };
    let signing_input = format!("{protected_b64}.{payload_b64}");
    let signature_b64 = acct.sign_es256(signing_input.as_bytes())?;
    Ok(json!({
        "protected": protected_b64,
        "payload": payload_b64,
        "signature": signature_b64
    }))
}

async fn post_jws(
    client: &Client,
    url: &str,
    acct: &AcmeAccountKey,
    kid: Option<&str>,
    nonce: &str,
    payload: Option<&Value>,
) -> anyhow::Result<(http::HeaderMap, Value, Option<String>)> {
    let jws = build_jws_body(url, acct, kid, nonce, payload)?;
    let resp = tokio::time::timeout(
        ACME_HTTP_TIMEOUT,
        client
            .post(url)
            .header("content-type", "application/jose+json")
            .json(&jws)
            .send(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("ACME JWS 请求超时 [{url}]"))?
    .map_err(|err| anyhow::anyhow!("ACME JWS 请求失败 [{url}]: {err}"))?;

    let next_nonce = resp
        .headers()
        .get("replay-nonce")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let headers = resp.headers().clone();
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("ACME 接口 [{url}] 返回异常状态码 {status}: {text}");
    }
    let body: Value = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text)
            .map_err(|err| anyhow::anyhow!("解析 ACME 响应 JSON 失败 [{url}]: {err}"))?
    };
    Ok((headers, body, next_nonce))
}

async fn download_certificate_pem(
    client: &Client,
    cert_url: &str,
    acct: &AcmeAccountKey,
    kid: &str,
    nonce: &str,
) -> anyhow::Result<String> {
    let jws = build_jws_body(cert_url, acct, Some(kid), nonce, None)?;
    let resp = tokio::time::timeout(
        ACME_HTTP_TIMEOUT,
        client
            .post(cert_url)
            .header("content-type", "application/jose+json")
            .header("accept", "application/pem-certificate-chain")
            .json(&jws)
            .send(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("下载 ACME 证书链超时"))?
    .map_err(|err| anyhow::anyhow!("下载 ACME 证书链失败: {err}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("下载 ACME 证书链返回异常状态码 {status}: {text}");
    }
    resp.text()
        .await
        .map_err(|err| anyhow::anyhow!("读取 ACME 证书链文本失败: {err}"))
}

/// 生成 ECDSA P-256 域名私钥 PEM 与包含全部 SAN 域名的 DER CSR。
fn generate_domain_key_and_csr(domains: &[String]) -> anyhow::Result<(String, Vec<u8>)> {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let ec_key = EcKey::generate(&group)?;
    let pkey = PKey::from_ec_key(ec_key)?;
    let key_pem = String::from_utf8(pkey.private_key_to_pem_pkcs8()?)?;

    let mut req_builder = X509ReqBuilder::new()?;
    let mut name_builder = X509NameBuilder::new()?;
    name_builder.append_entry_by_text("CN", domains[0].trim())?;
    req_builder.set_subject_name(&name_builder.build())?;
    req_builder.set_pubkey(&pkey)?;

    let mut san = SubjectAlternativeName::new();
    for d in domains {
        san.dns(d.trim());
    }
    let ctx = req_builder.x509v3_context(None);
    let ext = san.build(&ctx)?;
    let mut exts = Stack::new()?;
    exts.push(ext)?;
    req_builder.add_extensions(&exts)?;
    req_builder.sign(&pkey, MessageDigest::sha256())?;

    Ok((key_pem, req_builder.build().to_der()?))
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn http01_rejects_wildcard_domains_and_requires_dns01() {
        let req = AcmeIssueRequest {
            certificate_id: "wild".to_string(),
            domains: vec!["*.example.com".to_string()],
            email: "ops@example.com".to_string(),
            directory_url: None,
            challenge: AcmeChallengeMethod::Http01,
        };
        assert!(validate_issue_request(&req).is_err());

        let dns_req = AcmeIssueRequest {
            challenge: AcmeChallengeMethod::Dns01Webhook {
                webhook_url: "https://dns.internal/acme".to_string(),
                auth_token: None,
                propagation_wait_secs: 5,
            },
            ..req
        };
        assert!(validate_issue_request(&dns_req).is_ok());
    }
}
