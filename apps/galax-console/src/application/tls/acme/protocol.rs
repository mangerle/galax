//! RFC 8555 ACME 协议层：HTTP 单例客户端、ES256 JWS 签名会话、Replay-Nonce 自动重试与 CSR 生成。

use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use openssl::bn::{BigNum, BigNumContext};
use openssl::ec::{EcGroup, EcKey};
use openssl::ecdsa::EcdsaSig;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::PKey;
use openssl::stack::Stack;
use openssl::x509::extension::SubjectAlternativeName;
use openssl::x509::{X509NameBuilder, X509ReqBuilder};
use reqwest::Client;
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use galax_common::{OutboundUrlPolicy, validate_outbound_url};

/// ACME 单次 HTTP 请求超时。
pub(super) const ACME_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
/// 挑战状态轮询最大次数与间隔。
pub(super) const MAX_CHALLENGE_POLL_ATTEMPTS: usize = 30;
pub(super) const CHALLENGE_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// RFC 8555 `badNonce` 错误自动重试次数上限。
const MAX_BAD_NONCE_RETRIES: usize = 2;
/// RFC 8555 `badNonce` 标准错误类型标识。
const ACME_BAD_NONCE_TYPE: &str = "urn:ietf:params:acme:error:badNonce";

/// 校验 ACME 与 Webhook 出站 URL（统一复用 `galax_common::net::validate_outbound_url`，含异步 DNS Rebinding 防护）。
pub(super) async fn validate_acme_url(raw: &str, label: &str) -> anyhow::Result<()> {
    validate_outbound_url(
        raw,
        OutboundUrlPolicy {
            label,
            allow_plain_http: false,
            allow_http_loopback: true,
            resolve_dns: true,
        },
    )
    .await
    .map(|_| ())
    .map_err(|msg| anyhow::anyhow!(msg))
}

pub(super) fn shared_acme_http_client() -> anyhow::Result<&'static Client> {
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

pub(super) fn require_dir_field(dir: &Value, key: &str) -> anyhow::Result<String> {
    dir.get(key)
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .ok_or_else(|| anyhow::anyhow!("ACME Directory 缺少 [{key}] 字段"))
}

pub(super) async fn fetch_nonce(client: &Client, new_nonce_url: &str) -> anyhow::Result<String> {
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

pub(super) struct AcmeAccountKey {
    ec_key: EcKey<openssl::pkey::Private>,
    jwk: Value,
    pub(super) jwk_thumbprint: String,
}

impl AcmeAccountKey {
    pub(super) fn generate() -> anyhow::Result<Self> {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)
            .map_err(|err| anyhow::anyhow!("创建 P-256 椭圆曲线失败: {err}"))?;
        let ec_key = EcKey::generate(&group)
            .map_err(|err| anyhow::anyhow!("生成 ACME 账户密钥失败: {err}"))?;
        let mut ctx = BigNumContext::new()
            .map_err(|err| anyhow::anyhow!("创建 BigNumContext 失败: {err}"))?;
        let mut x = BigNum::new()?;
        let mut y = BigNum::new()?;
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

pub(super) fn build_jws_body(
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

/// 收敛单次 ACME 签发流程中的 JWS 签名与 Replay-Nonce 上下文，并统一处理 `badNonce` 自动重试。
pub(super) struct AcmeJwsSession<'a> {
    pub(super) client: &'a Client,
    pub(super) acct: &'a AcmeAccountKey,
    pub(super) new_nonce_url: &'a str,
    pub(super) kid: Option<String>,
    pub(super) nonce: String,
}

impl AcmeJwsSession<'_> {
    async fn send_jws_raw(
        &mut self,
        url: &str,
        payload: Option<&Value>,
        accept: Option<&str>,
    ) -> anyhow::Result<(http::HeaderMap, String)> {
        for attempt in 0..=MAX_BAD_NONCE_RETRIES {
            let jws = build_jws_body(url, self.acct, self.kid.as_deref(), &self.nonce, payload)?;
            let mut req = self
                .client
                .post(url)
                .header("content-type", "application/jose+json")
                .json(&jws);
            if let Some(accept_val) = accept {
                req = req.header("accept", accept_val);
            }
            let resp = tokio::time::timeout(ACME_HTTP_TIMEOUT, req.send())
                .await
                .map_err(|_| anyhow::anyhow!("ACME JWS 请求超时 [{url}]"))?
                .map_err(|err| anyhow::anyhow!("ACME JWS 请求失败 [{url}]: {err}"))?;

            let next_nonce = resp
                .headers()
                .get("replay-nonce")
                .and_then(|v| v.to_str().ok())
                .map(ToString::to_string);
            if let Some(ref n) = next_nonce {
                self.nonce = n.clone();
            }
            let headers = resp.headers().clone();
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if status.is_success() {
                return Ok((headers, text));
            }
            if is_bad_nonce_response(&text) && attempt < MAX_BAD_NONCE_RETRIES {
                if next_nonce.is_none() {
                    self.nonce = fetch_nonce(self.client, self.new_nonce_url).await?;
                }
                log::warn!(
                    "ACME 请求 [{url}] 触发 badNonce，刷新 nonce 后第 {} 次重试",
                    attempt.saturating_add(1)
                );
                continue;
            }
            anyhow::bail!("ACME 接口 [{url}] 返回异常状态码 {status}: {text}");
        }
        anyhow::bail!("ACME 接口 [{url}] 连续触发 badNonce 超出重试上限")
    }

    pub(super) async fn post_jws(
        &mut self,
        url: &str,
        payload: Option<&Value>,
    ) -> anyhow::Result<(http::HeaderMap, Value)> {
        let (headers, text) = self.send_jws_raw(url, payload, None).await?;
        let body: Value = if text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&text)
                .map_err(|err| anyhow::anyhow!("解析 ACME 响应 JSON 失败 [{url}]: {err}"))?
        };
        Ok((headers, body))
    }

    pub(super) async fn download_certificate_pem(
        &mut self,
        cert_url: &str,
    ) -> anyhow::Result<String> {
        let (_headers, pem) = self
            .send_jws_raw(cert_url, None, Some("application/pem-certificate-chain"))
            .await?;
        Ok(pem)
    }
}

pub(super) async fn trigger_and_poll_challenge(
    session: &mut AcmeJwsSession<'_>,
    chal_url: &str,
    authz_url: &str,
) -> anyhow::Result<()> {
    let empty_obj = json!({});
    let _ = session.post_jws(chal_url, Some(&empty_obj)).await?;

    for _ in 0..MAX_CHALLENGE_POLL_ATTEMPTS {
        let (_h, authz) = session.post_jws(authz_url, None).await?;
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

pub(super) fn is_bad_nonce_response(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("type")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .is_some_and(|err_type| err_type == ACME_BAD_NONCE_TYPE)
}

/// 生成 ECDSA P-256 域名私钥 PEM 与包含全部 SAN 域名的 DER CSR。
pub(super) fn generate_domain_key_and_csr(domains: &[String]) -> anyhow::Result<(String, Vec<u8>)> {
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
