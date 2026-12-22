//! OIDC 登录事务与会话持久化、Cookie 编解码及防伪造身份头注入。

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::header::{COOKIE, HeaderName, HeaderValue};
use pingora::proxy::Session;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context::PluginCtx;
use crate::impls::{
    claim_to_header_value, inject_header_safely, mark_custom_auth_credentials,
    remove_all_req_headers, sanitize_header_value,
};
use crate::redis::RedisService;
use galax_plugin_schema::oidc_auth::{META, OidcAuthConfig, OidcSameSite};

use super::crypto::{SessionCipher, random_b64url};

/// 浏览器单 Cookie 安全上限（留足余量低于 RFC 6265 4096 字节硬限制）。
const MAX_COOKIE_VALUE_BYTES: usize = 3900;
const TX_COOKIE_SUFFIX: &str = "_tx";

/// 登录事务载荷（短时加密 Cookie，绑定 `state`、`nonce`、PKCE 与回跳路径）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct OidcTransaction {
    pub state: String,
    pub nonce: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_verifier: Option<String>,
    pub return_to: String,
    pub exp: u64,
}

/// 持久化会话载荷（仅保留实际消费的字段，避免在 Redis 或 Cookie 中存放无人使用的 `refresh_token`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct OidcSessionPayload {
    pub claims: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    pub exp: u64,
}

/// 编译期固化的会话存储运行时状态。
pub(super) enum SessionBackend {
    Cookie,
    Redis {
        redis: Arc<dyn RedisService>,
        namespace: String,
        timeout: Duration,
    },
}

/// 封装会话存储、Cookie 属性与上游头注入配置，收敛会话生命周期职责。
pub(super) struct SessionManager {
    pub cipher: SessionCipher,
    pub backend: SessionBackend,
    pub cookie_name: String,
    pub tx_cookie_name: String,
    pub cookie_secure: bool,
    pub cookie_same_site: OidcSameSite,
    pub cookie_domain: Option<String>,
    pub session_ttl_secs: u64,
    pub transaction_ttl_secs: u64,
    pub inject_claims: Vec<(String, HeaderName)>,
    pub inject_access_token_header: Option<HeaderName>,
    pub inject_id_token_header: Option<HeaderName>,
}

impl SessionManager {
    pub(super) fn from_config(
        config: &OidcAuthConfig,
        cipher: SessionCipher,
        backend: SessionBackend,
        inject_claims: Vec<(String, HeaderName)>,
        inject_access_token_header: Option<HeaderName>,
        inject_id_token_header: Option<HeaderName>,
    ) -> Self {
        let tx_cookie_name = format!("{}{TX_COOKIE_SUFFIX}", config.cookie_name);
        Self {
            cipher,
            backend,
            cookie_name: config.cookie_name.clone(),
            tx_cookie_name,
            cookie_secure: config.cookie_secure,
            cookie_same_site: config.cookie_same_site,
            cookie_domain: config.cookie_domain.clone(),
            session_ttl_secs: config.session_ttl_secs,
            transaction_ttl_secs: config.transaction_ttl_secs,
            inject_claims,
            inject_access_token_header,
            inject_id_token_header,
        }
    }

    pub(super) fn keeps_raw_tokens(&self) -> bool {
        matches!(self.backend, SessionBackend::Redis { .. })
            || self.inject_access_token_header.is_some()
            || self.inject_id_token_header.is_some()
    }

    fn redis_session_key(&self, namespace: &str, session_id: &str) -> String {
        format!("oidc:sess:{namespace}:{session_id}")
    }

    pub(super) fn build_cookie_header(
        &self,
        name: &str,
        value: &str,
        max_age_secs: i64,
    ) -> Option<HeaderValue> {
        let mut s = format!("{name}={value}; Path=/; HttpOnly; Max-Age={max_age_secs}");
        s.push_str("; SameSite=");
        s.push_str(self.cookie_same_site.as_str());
        if self.cookie_secure {
            s.push_str("; Secure");
        }
        if let Some(ref domain) = self.cookie_domain
            && !domain.trim().is_empty()
        {
            s.push_str("; Domain=");
            s.push_str(domain.trim());
        }
        HeaderValue::from_str(&s).ok()
    }

    /// 注入会话 claims 与可选令牌到上游请求头。
    /// 有值时直接交由 `inject_header_safely` 剥离伪造头并写入，无值时仅剥离一次，避免重复删除。
    pub(super) fn inject_session_headers(
        &self,
        session: &mut Session,
        ctx: &mut PluginCtx,
        payload: &OidcSessionPayload,
    ) {
        ctx.set_has_auth_credentials(true);
        mark_custom_auth_credentials(ctx);
        for (claim, header) in &self.inject_claims {
            if let Some(raw_val) = payload.claims.get(claim).and_then(claim_to_header_value) {
                let safe_val = sanitize_header_value(&raw_val);
                inject_header_safely(session, header, &safe_val, META.name);
            } else {
                remove_all_req_headers(session.req_header_mut(), header);
            }
        }
        inject_optional_token(
            session,
            self.inject_access_token_header.as_ref(),
            payload.access_token.as_deref(),
        );
        inject_optional_token(
            session,
            self.inject_id_token_header.as_ref(),
            payload.id_token.as_deref(),
        );
    }

    pub(super) async fn load_session(&self, cookie_val: &str) -> Option<OidcSessionPayload> {
        let now = now_unix_secs();
        let payload = match &self.backend {
            SessionBackend::Cookie => {
                let plaintext = self.cipher.open(cookie_val).ok()?;
                serde_json::from_slice::<OidcSessionPayload>(&plaintext).ok()?
            }
            SessionBackend::Redis {
                redis,
                namespace,
                timeout,
            } => {
                let key = self.redis_session_key(namespace, cookie_val);
                let raw = redis.get(&key, *timeout).await.ok().flatten()?;
                serde_json::from_str::<OidcSessionPayload>(&raw).ok()?
            }
        };
        (payload.exp > now).then_some(payload)
    }

    pub(super) async fn save_session(
        &self,
        payload: &OidcSessionPayload,
    ) -> Result<String, String> {
        match &self.backend {
            SessionBackend::Cookie => {
                let bytes = serde_json::to_vec(payload)
                    .map_err(|err| format!("序列化 OIDC 会话失败: {err}"))?;
                let sealed = self.cipher.seal(&bytes)?;
                if sealed.len() > MAX_COOKIE_VALUE_BYTES {
                    return Err(format!(
                        "OIDC 无状态加密 Cookie 大小 ({}B) 超过浏览器安全上限 ({MAX_COOKIE_VALUE_BYTES}B)，请切换 session_store 为 redis",
                        sealed.len()
                    ));
                }
                Ok(sealed)
            }
            SessionBackend::Redis {
                redis,
                namespace,
                timeout,
            } => {
                let sid = random_b64url(32);
                let key = self.redis_session_key(namespace, &sid);
                let json = serde_json::to_string(payload)
                    .map_err(|err| format!("序列化 OIDC Redis 会话失败: {err}"))?;
                let ttl = Duration::from_secs(self.session_ttl_secs);
                redis
                    .set_ex(&key, &json, ttl, *timeout)
                    .await
                    .map_err(|err| format!("写入 OIDC Redis 会话失败: {err}"))?;
                Ok(sid)
            }
        }
    }

    pub(super) async fn delete_redis_session(&self, session_cookie: Option<&str>) {
        if let (
            SessionBackend::Redis {
                redis,
                namespace,
                timeout,
            },
            Some(sid),
        ) = (&self.backend, session_cookie)
        {
            let key = self.redis_session_key(namespace, sid);
            let _ = redis.del(&key, *timeout).await;
        }
    }

    pub(super) fn seal_transaction(&self, tx: &OidcTransaction) -> Result<String, String> {
        let tx_json = serde_json::to_vec(tx).map_err(|err| format!("生成登录事务失败: {err}"))?;
        self.cipher.seal(&tx_json)
    }

    pub(super) fn open_transaction(&self, tx_raw: &str) -> Result<OidcTransaction, &'static str> {
        let tx_bytes = self
            .cipher
            .open(tx_raw)
            .map_err(|_| "OIDC 登录事务 Cookie 无效或被篡改")?;
        let tx = serde_json::from_slice::<OidcTransaction>(&tx_bytes)
            .map_err(|_| "OIDC 登录事务载荷损坏")?;
        if tx.exp <= now_unix_secs() {
            return Err("OIDC 登录事务已过期，请重新登录");
        }
        Ok(tx)
    }
}

fn inject_optional_token(session: &mut Session, header: Option<&HeaderName>, token: Option<&str>) {
    let Some(header) = header else {
        return;
    };
    if let Some(token) = token {
        inject_header_safely(session, header, token, META.name);
    } else {
        remove_all_req_headers(session.req_header_mut(), header);
    }
}

pub(super) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub(super) fn extract_cookie(session: &Session, target_name: &str) -> Option<String> {
    for header in session.req_header().headers.get_all(COOKIE) {
        let Ok(raw) = header.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if k.trim() == target_name {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}
