//! OIDC Discovery 文档拉取、JWKS 公钥缓存（带未知 `kid` 冷却防 DoS）与 Authorization Code Token 换取。

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::BytesMut;
use galax_common::{OutboundUrlPolicy, validate_outbound_url};
use galax_model::SecretString;
use galax_plugin_schema::oidc_auth::OidcTokenAuthMethod;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use parking_lot::RwLock;
use reqwest::Client;
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::gm::{CompiledSm2VerifyingKey, GmJwtAlg, GmJwtKeyRef, GmJwtValidation, verify_gm_jwt};

/// Discovery / JWKS / Token 响应最大允许体量（1MB，防畸形 IdP 响应耗尽内存）。
const MAX_OIDC_RESPONSE_BYTES: usize = 1024 * 1024;
/// 未知 `kid` 触发 JWKS 强制刷新的最小冷却间隔，防伪造 `kid` 放大打爆 IdP。
const JWKS_UNKNOWN_KID_COOLDOWN: Duration = Duration::from_secs(10);

/// OIDC Provider 元数据快照。
#[derive(Debug, Clone, Deserialize)]
pub(super) struct OidcMetadata {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
}

/// OIDC Token 端点响应载荷。
#[derive(Debug, Clone, Deserialize)]
pub(super) struct TokenResponse {
    pub id_token: String,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<u64>,
}

struct CachedJwks {
    keys_by_kid: HashMap<String, DecodingKey>,
    first_key: Option<DecodingKey>,
    fetched_at: Instant,
}

impl CachedJwks {
    fn from_jwk_set(jwks: &JwkSet) -> Self {
        let mut keys_by_kid = HashMap::with_capacity(jwks.keys.len());
        let mut first_key = None;
        for jwk in &jwks.keys {
            let Ok(decoding_key) = DecodingKey::from_jwk(jwk) else {
                continue;
            };
            if first_key.is_none() {
                first_key = Some(decoding_key.clone());
            }
            if let Some(kid) = &jwk.common.key_id {
                keys_by_kid.insert(kid.clone(), decoding_key);
            }
        }
        Self {
            keys_by_kid,
            first_key,
            fetched_at: Instant::now(),
        }
    }
}

/// 线程安全的 OIDC Discovery 与 JWKS 缓存管理器。
pub(super) struct OidcProviderState {
    issuer: String,
    client_id: String,
    client_secret: SecretString,
    redirect_uri: String,
    token_auth_method: OidcTokenAuthMethod,
    timeout: Duration,
    jwks_ttl: Duration,
    allow_plain_http: bool,
    overrides: EndpointOverrides,
    metadata: RwLock<Option<OidcMetadata>>,
    jwks: RwLock<Option<CachedJwks>>,
    refresh_lock: Mutex<()>,
    sm2_verifier: Option<CompiledSm2VerifyingKey>,
}

#[derive(Clone, Default)]
pub(super) struct EndpointOverrides {
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub jwks_uri: Option<String>,
    pub end_session_endpoint: Option<String>,
}

fn shared_http_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            Client::builder()
                .redirect(Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .pool_max_idle_per_host(32)
                .build()
                .map_err(|err| format!("初始化 OIDC HTTP 客户端失败: {err}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

async fn read_bounded_json<T: serde::de::DeserializeOwned>(
    resp: &mut reqwest::Response,
    deadline: tokio::time::Instant,
    label: &str,
) -> Result<T, String> {
    let mut buf = BytesMut::with_capacity(4096);
    let read_res = tokio::time::timeout_at(deadline, async {
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|err| format!("读取 {label} 响应失败: {err}"))?
        {
            if buf.len().saturating_add(chunk.len()) > MAX_OIDC_RESPONSE_BYTES {
                return Err(format!(
                    "{label} 响应体超过上限 {MAX_OIDC_RESPONSE_BYTES} 字节"
                ));
            }
            buf.extend_from_slice(&chunk);
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| format!("读取 {label} 响应超时"))?;
    read_res?;
    serde_json::from_slice(&buf).map_err(|err| format!("解析 {label} JSON 失败: {err}"))
}

/// [`OidcProviderState`] 构造参数对象。
pub(super) struct ProviderInitOptions {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: SecretString,
    pub redirect_uri: String,
    pub token_auth_method: OidcTokenAuthMethod,
    pub timeout: Duration,
    pub jwks_ttl: Duration,
    pub allow_plain_http: bool,
    pub overrides: EndpointOverrides,
    pub sm2_verifier: Option<CompiledSm2VerifyingKey>,
}

impl OidcProviderState {
    pub(super) fn new(opts: ProviderInitOptions) -> Self {
        Self {
            issuer: opts.issuer.trim_end_matches('/').to_string(),
            client_id: opts.client_id,
            client_secret: opts.client_secret,
            redirect_uri: opts.redirect_uri,
            token_auth_method: opts.token_auth_method,
            timeout: opts.timeout,
            jwks_ttl: opts.jwks_ttl,
            allow_plain_http: opts.allow_plain_http,
            overrides: opts.overrides,
            metadata: RwLock::new(None),
            jwks: RwLock::new(None),
            refresh_lock: Mutex::new(()),
            sm2_verifier: opts.sm2_verifier,
        }
    }

    fn url_policy(&self, label: &'static str) -> OutboundUrlPolicy<'static> {
        OutboundUrlPolicy {
            label,
            allow_plain_http: self.allow_plain_http,
            allow_http_loopback: true,
            resolve_dns: true,
        }
    }

    /// 获取或惰性拉取 OIDC Discovery 元数据（显式覆盖全部三个必需端点时零外部请求）。
    pub(super) async fn ensure_metadata(&self) -> Result<OidcMetadata, String> {
        if let Some(meta) = self.metadata.read().clone() {
            return Ok(meta);
        }
        let _guard = self.refresh_lock.lock().await;
        if let Some(meta) = self.metadata.read().clone() {
            return Ok(meta);
        }
        let meta = if let (Some(auth), Some(token), Some(jwks)) = (
            self.overrides.authorization_endpoint.clone(),
            self.overrides.token_endpoint.clone(),
            self.overrides.jwks_uri.clone(),
        ) {
            OidcMetadata {
                authorization_endpoint: auth,
                token_endpoint: token,
                jwks_uri: jwks,
                end_session_endpoint: self.overrides.end_session_endpoint.clone(),
            }
        } else {
            let discovery_url = format!("{}/.well-known/openid-configuration", self.issuer);
            let safe_url =
                validate_outbound_url(&discovery_url, self.url_policy("OIDC Discovery")).await?;
            let client = shared_http_client()?;
            let deadline = tokio::time::Instant::now() + self.timeout;
            let mut resp = tokio::time::timeout_at(deadline, client.get(&safe_url).send())
                .await
                .map_err(|_| "拉取 OIDC Discovery 文档超时".to_string())?
                .map_err(|err| format!("拉取 OIDC Discovery 文档失败: {err}"))?;
            if !resp.status().is_success() {
                return Err(format!("OIDC Discovery 返回异常状态码: {}", resp.status()));
            }
            let mut fetched: OidcMetadata =
                read_bounded_json(&mut resp, deadline, "OIDC Discovery").await?;
            if let Some(v) = &self.overrides.authorization_endpoint {
                fetched.authorization_endpoint = v.clone();
            }
            if let Some(v) = &self.overrides.token_endpoint {
                fetched.token_endpoint = v.clone();
            }
            if let Some(v) = &self.overrides.jwks_uri {
                fetched.jwks_uri = v.clone();
            }
            if let Some(v) = &self.overrides.end_session_endpoint {
                fetched.end_session_endpoint = Some(v.clone());
            }
            fetched
        };
        *self.metadata.write() = Some(meta.clone());
        Ok(meta)
    }

    /// 授权码换取 Token（支持 `client_secret_basic` / `client_secret_post` 与 PKCE `code_verifier`）。
    pub(super) async fn exchange_code(
        &self,
        code: &str,
        code_verifier: Option<&str>,
    ) -> Result<TokenResponse, String> {
        let meta = self.ensure_metadata().await?;
        let safe_url =
            validate_outbound_url(&meta.token_endpoint, self.url_policy("OIDC Token")).await?;
        let client = shared_http_client()?;
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", self.redirect_uri.as_str()),
        ];
        if let Some(verifier) = code_verifier {
            form.push(("code_verifier", verifier));
        }
        let mut req = client.post(&safe_url);
        match self.token_auth_method {
            OidcTokenAuthMethod::ClientSecretBasic => {
                req = req.basic_auth(&self.client_id, Some(self.client_secret.expose_secret()));
            }
            OidcTokenAuthMethod::ClientSecretPost => {
                form.push(("client_id", self.client_id.as_str()));
                form.push(("client_secret", self.client_secret.expose_secret()));
            }
        }
        let body = {
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in &form {
                ser.append_pair(k, v);
            }
            ser.finish()
        };
        req = req
            .header(
                http::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body);
        let deadline = tokio::time::Instant::now() + self.timeout;
        let mut resp = tokio::time::timeout_at(deadline, req.send())
            .await
            .map_err(|_| "OIDC Token 换取超时".to_string())?
            .map_err(|err| format!("OIDC Token 换取请求失败: {err}"))?;
        if !resp.status().is_success() {
            return Err(format!("OIDC Token 端点返回异常状态码: {}", resp.status()));
        }
        read_bounded_json(&mut resp, deadline, "OIDC Token").await
    }

    /// 验证 `id_token` 签名（JWKS）、`iss`、`aud`、`exp`、`nbf` 与 `nonce`。
    pub(super) async fn verify_id_token(
        &self,
        id_token: &str,
        expected_nonce: &str,
    ) -> Result<Value, String> {
        if let Some(claims) = self.try_verify_sm2_id_token(id_token)? {
            let actual_nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
            if actual_nonce != expected_nonce {
                return Err("id_token nonce 校验不匹配（疑似重放攻击）".to_string());
            }
            return Ok(claims);
        }
        let header =
            decode_header(id_token).map_err(|err| format!("解析 id_token Header 失败: {err}"))?;
        let jwk_key = self.resolve_decoding_key(header.kid.as_deref()).await?;
        let alg = match header.alg {
            Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::ES256
            | Algorithm::ES384 => header.alg,
            other => return Err(format!("不支持的 id_token 签名算法: {other:?}")),
        };
        let mut validation = Validation::new(alg);
        validation.set_issuer(&[self.issuer.as_str()]);
        validation.set_audience(&[self.client_id.as_str()]);
        validation.validate_exp = true;
        validation.validate_nbf = true;
        validation.leeway = 60;

        let data = decode::<Value>(id_token, &jwk_key, &validation)
            .map_err(|err| format!("id_token 验签失败: {err}"))?;
        let actual_nonce = data
            .claims
            .get("nonce")
            .and_then(Value::as_str)
            .unwrap_or("");
        if actual_nonce != expected_nonce {
            return Err("id_token nonce 校验不匹配（疑似重放攻击）".to_string());
        }
        Ok(data.claims)
    }

    fn try_verify_sm2_id_token(&self, id_token: &str) -> Result<Option<Value>, String> {
        let Some(header_b64) = id_token.split('.').next() else {
            return Ok(None);
        };
        let Ok(header_bytes) = URL_SAFE_NO_PAD.decode(header_b64) else {
            return Ok(None);
        };
        let Ok(header_json) = serde_json::from_slice::<Value>(&header_bytes) else {
            return Ok(None);
        };
        let Some(alg_str) = header_json.get("alg").and_then(Value::as_str) else {
            return Ok(None);
        };
        if GmJwtAlg::parse(alg_str) != Some(GmJwtAlg::Sm2) {
            return Ok(None);
        }
        let Some(vk) = self.sm2_verifier.as_ref() else {
            return Err("收到 SM2 签名的 id_token，但未配置 sm2_public_key 公钥 PEM".to_string());
        };
        let opts = GmJwtValidation {
            issuer: Some(self.issuer.as_str()),
            audience: Some(self.client_id.as_str()),
            leeway_seconds: 60,
            require_exp: true,
        };
        let claims = verify_gm_jwt(id_token, GmJwtAlg::Sm2, GmJwtKeyRef::Sm2(vk), &opts)
            .map_err(|msg| msg.to_string())?;
        Ok(Some(claims))
    }

    async fn resolve_decoding_key(&self, kid: Option<&str>) -> Result<DecodingKey, String> {
        if let Some(key) = self.find_cached_key(kid, false) {
            return Ok(key);
        }
        self.refresh_jwks(kid.is_some()).await?;
        self.find_cached_key(kid, true)
            .ok_or_else(|| "JWKS 中未找到匹配 id_token 的签名公钥".to_string())
    }

    fn find_cached_key(&self, kid: Option<&str>, allow_expired: bool) -> Option<DecodingKey> {
        let guard = self.jwks.read();
        let cached = guard.as_ref()?;
        if !allow_expired && cached.fetched_at.elapsed() >= self.jwks_ttl {
            return None;
        }
        match kid {
            Some(target) => cached.keys_by_kid.get(target).cloned(),
            None => cached.first_key.clone(),
        }
    }

    async fn refresh_jwks(&self, unknown_kid: bool) -> Result<(), String> {
        let meta = self.ensure_metadata().await?;
        let _guard = self.refresh_lock.lock().await;
        if let Some(cached) = self.jwks.read().as_ref() {
            let elapsed = cached.fetched_at.elapsed();
            if unknown_kid && elapsed < JWKS_UNKNOWN_KID_COOLDOWN {
                return Err("JWKS 刷新冷却中（防伪造 kid 攻击）".to_string());
            }
            if !unknown_kid && elapsed < self.jwks_ttl {
                return Ok(());
            }
        }
        let safe_url = validate_outbound_url(&meta.jwks_uri, self.url_policy("OIDC JWKS")).await?;
        let client = shared_http_client()?;
        let deadline = tokio::time::Instant::now() + self.timeout;
        let mut resp = tokio::time::timeout_at(deadline, client.get(&safe_url).send())
            .await
            .map_err(|_| "拉取 OIDC JWKS 超时".to_string())?
            .map_err(|err| format!("拉取 OIDC JWKS 失败: {err}"))?;
        if !resp.status().is_success() {
            return Err(format!("OIDC JWKS 端点返回异常状态码: {}", resp.status()));
        }
        let jwks: JwkSet = read_bounded_json(&mut resp, deadline, "OIDC JWKS").await?;
        *self.jwks.write() = Some(CachedJwks::from_jwk_set(&jwks));
        Ok(())
    }
}
