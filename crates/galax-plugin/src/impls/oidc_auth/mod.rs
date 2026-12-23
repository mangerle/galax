//! OidcAuth（OIDC / OAuth2 授权码流）插件运行时实现。
//!
//! # 设计原理（Why）
//! - 完整覆盖 Authorization Code + PKCE（S256）+ `state` + `nonce` + JWKS 验签闭环；
//! - 默认无状态 AES-256-GCM 加密 Cookie（零外部依赖，多节点共享 `session_secret` 即互通）；
//! - 可选复用 `PluginBuildContext::redis()` 切换为 Redis 有状态会话，Cookie 仅保留不透明
//!   `session_id`，突破 4KB Cookie 限制并支持服务端主动登出销毁；
//! - 所有注入上游的 Claims / Token 头在写入前强制剥离客户端伪造的同名头，回跳 URL 严格限定
//!   为单斜杠相对路径防 Open Redirect，登出接口校验同源请求防跨站强制登出（Logout CSRF）。

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{ACCEPT, HOST, HeaderValue, LOCATION, ORIGIN, REFERER, SET_COOKIE};
use pingora::proxy::Session;

use crate::context::PluginCtx;
use crate::impls::{parse_header_name, query_values};
use crate::runtime::PluginBuildContext;
use crate::traits::{
    GatewayPlugin, GatewayPluginWithConfig, HookOutput, PluginAction, PluginPhases,
    ShortCircuitHeader, ShortCircuitHeaders,
};

pub use galax_plugin_schema::oidc_auth::*;

mod crypto;
mod discovery;
mod session;

#[cfg(test)]
mod tests;

use crypto::{SessionCipher, pkce_s256_challenge, random_b64url};
use discovery::{EndpointOverrides, OidcProviderState, ProviderInitOptions};
use session::{
    OidcSessionPayload, OidcTransaction, SessionBackend, SessionManager, extract_cookie,
    now_unix_secs,
};

/// OidcAuth 插件运行时实例。
pub struct OidcAuthPlugin {
    config: OidcAuthConfig,
    provider: OidcProviderState,
    sessions: SessionManager,
}

impl OidcAuthPlugin {
    /// 基于配置与网关实例上下文构建插件实例。
    ///
    /// # Errors
    /// 配置校验失败、头名非法或选择 Redis 会话模式但未启用 Redis 连接池时返回错误。
    pub fn from_config_and_context(
        config: OidcAuthConfig,
        context: &PluginBuildContext,
    ) -> anyhow::Result<Self> {
        validate_oidc_auth_config(&config)?;
        let cipher = SessionCipher::from_secret(config.session_secret.expose_secret())
            .map_err(|msg| anyhow::anyhow!(msg))?;
        let backend = build_session_backend(&config.session_store, context)?;
        let (inject_claims, inject_access_token_header, inject_id_token_header) =
            parse_injection_headers(&config)?;
        let provider = OidcProviderState::new(ProviderInitOptions {
            issuer: config.issuer.clone(),
            client_id: config.client_id.clone(),
            client_secret: config.client_secret.clone(),
            redirect_uri: config.redirect_uri.clone(),
            token_auth_method: config.token_auth_method,
            timeout: Duration::from_millis(config.discovery_timeout_ms),
            jwks_ttl: Duration::from_secs(config.jwks_cache_ttl_secs),
            allow_plain_http: config.allow_plain_http,
            overrides: EndpointOverrides {
                authorization_endpoint: config.authorization_endpoint.clone(),
                token_endpoint: config.token_endpoint.clone(),
                jwks_uri: config.jwks_uri.clone(),
                end_session_endpoint: config.end_session_endpoint.clone(),
            },
            sm2_verifier: config
                .sm2_public_key
                .as_deref()
                .map(|pem| {
                    crate::gm::CompiledSm2VerifyingKey::from_pem(pem)
                        .map_err(|msg| anyhow::anyhow!(msg))
                })
                .transpose()?,
        });
        let sessions = SessionManager::from_config(
            &config,
            cipher,
            backend,
            inject_claims,
            inject_access_token_header,
            inject_id_token_header,
        );
        Ok(Self {
            config,
            provider,
            sessions,
        })
    }

    fn is_excluded(&self, path: &str) -> bool {
        self.config.exclude_paths.iter().any(|pattern| {
            if let Some(prefix) = pattern.strip_suffix('*') {
                path.starts_with(prefix)
            } else {
                path == pattern
            }
        })
    }

    fn should_redirect(&self, session: &Session) -> bool {
        match self.config.unauth_action {
            OidcUnauthAction::Redirect => true,
            OidcUnauthAction::Deny => false,
            OidcUnauthAction::Auto => {
                let is_xhr = session
                    .req_header()
                    .headers
                    .get("x-requested-with")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.eq_ignore_ascii_case("XMLHttpRequest"));
                if is_xhr {
                    return false;
                }
                session
                    .req_header()
                    .headers
                    .get(ACCEPT)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|accept| accept.contains("text/html"))
            }
        }
    }

    fn build_redirect_action(
        &self,
        location: &str,
        set_cookies: &[String],
        reason: &'static str,
    ) -> PluginAction {
        let mut headers: Vec<ShortCircuitHeader> = Vec::with_capacity(1 + set_cookies.len());
        if let Ok(loc) = HeaderValue::from_str(location) {
            headers.push((LOCATION, loc));
        }
        for cookie in set_cookies {
            if let Ok(hv) = HeaderValue::from_str(cookie) {
                headers.push((SET_COOKIE, hv));
            }
        }
        PluginAction::ShortCircuit {
            status: 302,
            body: Bytes::new(),
            headers: Some(ShortCircuitHeaders::from(headers)),
            reason: Some(Cow::Borrowed(reason)),
        }
    }

    async fn start_login(&self, return_to: String) -> PluginAction {
        let meta = match self.provider.ensure_metadata().await {
            Ok(meta) => meta,
            Err(err) => {
                log::warn!("OidcAuth 初始化 Discovery 失败: {err}");
                return PluginAction::reject(502, "Bad Gateway", "OIDC 认证服务元数据不可用");
            }
        };

        let state = random_b64url(24);
        let nonce = random_b64url(24);
        let code_verifier = self.config.pkce_enabled.then(|| random_b64url(32));
        let tx = OidcTransaction {
            state: state.clone(),
            nonce: nonce.clone(),
            code_verifier: code_verifier.clone(),
            return_to: sanitize_return_to(&return_to),
            exp: now_unix_secs().saturating_add(self.sessions.transaction_ttl_secs),
        };
        let Ok(tx_cookie_val) = self.sessions.seal_transaction(&tx) else {
            return PluginAction::reject(500, "Internal Server Error", "加密登录事务失败");
        };
        let Some(tx_cookie) = self.sessions.build_cookie_header(
            &self.sessions.tx_cookie_name,
            &tx_cookie_val,
            self.sessions.transaction_ttl_secs as i64,
        ) else {
            return PluginAction::reject(500, "Internal Server Error", "构建事务 Cookie 失败");
        };

        let Ok(mut auth_url) = url::Url::parse(&meta.authorization_endpoint) else {
            return PluginAction::reject(502, "Bad Gateway", "OIDC 授权端点 URL 非法");
        };
        {
            let mut pairs = auth_url.query_pairs_mut();
            pairs
                .append_pair("response_type", "code")
                .append_pair("client_id", &self.config.client_id)
                .append_pair("redirect_uri", &self.config.redirect_uri)
                .append_pair("scope", &self.config.scopes.join(" "))
                .append_pair("state", &state)
                .append_pair("nonce", &nonce);
            if let Some(ref verifier) = code_verifier {
                pairs
                    .append_pair("code_challenge", &pkce_s256_challenge(verifier))
                    .append_pair("code_challenge_method", "S256");
            }
        }
        let cookie_str = tx_cookie.to_str().unwrap_or_default().to_string();
        self.build_redirect_action(auth_url.as_str(), &[cookie_str], "重定向至 OIDC 登录页")
    }

    fn verify_callback_transaction(
        &self,
        query: &str,
        tx_cookie: Option<&str>,
    ) -> Result<(OidcTransaction, String), PluginAction> {
        let Some(tx_raw) = tx_cookie else {
            return Err(PluginAction::reject(
                401,
                "Unauthorized",
                "缺少 OIDC 登录事务 Cookie",
            ));
        };
        let tx = self
            .sessions
            .open_transaction(tx_raw)
            .map_err(|msg| PluginAction::reject(401, "Unauthorized", msg))?;
        let Some(state) = query_values(query, "state", true).next() else {
            return Err(PluginAction::reject(
                400,
                "Bad Request",
                "OIDC 回调缺少 state 参数",
            ));
        };
        if state.as_ref() != tx.state {
            return Err(PluginAction::reject(
                401,
                "Unauthorized",
                "OIDC state 校验不匹配",
            ));
        }
        let Some(code) = query_values(query, "code", true).next() else {
            return Err(PluginAction::reject(
                400,
                "Bad Request",
                "OIDC 回调缺少 code 参数",
            ));
        };
        Ok((tx, code.into_owned()))
    }

    async fn handle_callback(&self, query: &str, tx_cookie: Option<&str>) -> PluginAction {
        let (tx, code) = match self.verify_callback_transaction(query, tx_cookie) {
            Ok(pair) => pair,
            Err(action) => return action,
        };
        let token_resp = match self
            .provider
            .exchange_code(&code, tx.code_verifier.as_deref())
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                log::warn!("OidcAuth 换取 Token 失败: {err}");
                return PluginAction::reject(502, "Bad Gateway", "OIDC 授权码换取令牌失败");
            }
        };
        let claims = match self
            .provider
            .verify_id_token(&token_resp.id_token, &tx.nonce)
            .await
        {
            Ok(claims) => claims,
            Err(err) => {
                log::warn!("OidcAuth 校验 id_token 失败: {err}");
                return PluginAction::reject(401, "Unauthorized", "OIDC ID Token 校验失败");
            }
        };
        self.complete_login_session(tx, token_resp, claims).await
    }

    async fn complete_login_session(
        &self,
        tx: OidcTransaction,
        token_resp: discovery::TokenResponse,
        claims: serde_json::Value,
    ) -> PluginAction {
        let mut ttl_secs = self.sessions.session_ttl_secs;
        if let Some(exp_in) = token_resp.expires_in
            && exp_in > 0
        {
            ttl_secs = ttl_secs.min(exp_in);
        }
        let keep_tokens = self.sessions.keeps_raw_tokens();
        let session_payload = OidcSessionPayload {
            claims,
            access_token: keep_tokens.then_some(token_resp.access_token).flatten(),
            id_token: keep_tokens.then_some(token_resp.id_token),
            exp: now_unix_secs().saturating_add(ttl_secs),
        };
        let cookie_val = match self.sessions.save_session(&session_payload).await {
            Ok(val) => val,
            Err(err) => {
                log::warn!("OidcAuth 保存会话失败: {err}");
                return PluginAction::reject(500, "Internal Server Error", "保存 OIDC 会话失败");
            }
        };
        let mut set_cookies = Vec::with_capacity(2);
        if let Some(sess_hv) = self.sessions.build_cookie_header(
            &self.sessions.cookie_name,
            &cookie_val,
            ttl_secs as i64,
        ) && let Ok(s) = sess_hv.to_str()
        {
            set_cookies.push(s.to_string());
        }
        if let Some(clear_tx) =
            self.sessions
                .build_cookie_header(&self.sessions.tx_cookie_name, "", 0)
            && let Ok(s) = clear_tx.to_str()
        {
            set_cookies.push(s.to_string());
        }
        self.build_redirect_action(&tx.return_to, &set_cookies, "OIDC 登录成功并建立会话")
    }

    async fn handle_logout(&self, session_cookie: Option<&str>) -> PluginAction {
        let id_token_hint = match session_cookie {
            Some(cookie_val) => self
                .sessions
                .load_session(cookie_val)
                .await
                .and_then(|p| p.id_token),
            None => None,
        };
        self.sessions.delete_redis_session(session_cookie).await;
        let mut cookies = Vec::with_capacity(1);
        if let Some(clear) = self
            .sessions
            .build_cookie_header(&self.sessions.cookie_name, "", 0)
            && let Ok(s) = clear.to_str()
        {
            cookies.push(s.to_string());
        }
        let target = self.resolve_logout_redirect(id_token_hint.as_deref());
        self.build_redirect_action(&target, &cookies, "OIDC 登出并清除会话")
    }

    fn resolve_logout_redirect(&self, id_token_hint: Option<&str>) -> String {
        if let Some(endpoint) = self.config.end_session_endpoint.as_deref()
            && let Ok(mut url) = url::Url::parse(endpoint)
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("client_id", &self.config.client_id);
            if let Some(hint) = id_token_hint {
                pairs.append_pair("id_token_hint", hint);
            }
            if let Some(post_logout) = self.config.post_logout_redirect_uri.as_deref() {
                pairs.append_pair("post_logout_redirect_uri", post_logout);
            }
            drop(pairs);
            return url.into();
        }
        self.config
            .post_logout_redirect_uri
            .clone()
            .unwrap_or_else(|| "/".to_string())
    }
}

impl GatewayPlugin for OidcAuthPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        PluginPhases::REQUEST_FILTER
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        let path = session.req_header().uri.path();
        if self.is_excluded(path) {
            return HookOutput::Ready(Ok(PluginAction::Continue));
        }
        if path == self.config.callback_path {
            let query = session.req_header().uri.query().unwrap_or("").to_string();
            let tx_cookie = extract_cookie(session, &self.sessions.tx_cookie_name);
            return HookOutput::Pending(Box::pin(async move {
                Ok(self.handle_callback(&query, tx_cookie.as_deref()).await)
            }));
        }
        if self.config.logout_path.as_deref() == Some(path) {
            if !is_same_origin_logout_request(session, &self.config.redirect_uri) {
                log::warn!("OidcAuth 拦截疑似跨站登出请求（CSRF 防护）");
                return HookOutput::Ready(Ok(PluginAction::reject(
                    403,
                    "Forbidden",
                    "拒绝跨站登出请求",
                )));
            }
            let session_cookie = extract_cookie(session, &self.sessions.cookie_name);
            return HookOutput::Pending(Box::pin(async move {
                Ok(self.handle_logout(session_cookie.as_deref()).await)
            }));
        }

        let session_cookie = extract_cookie(session, &self.sessions.cookie_name);
        let should_redirect = self.should_redirect(session);
        let return_to = should_redirect.then(|| {
            session
                .req_header()
                .uri
                .path_and_query()
                .map(|pq| pq.as_str().to_string())
                .unwrap_or_else(|| path.to_string())
        });
        HookOutput::Pending(Box::pin(async move {
            if let Some(ref cookie_val) = session_cookie
                && let Some(payload) = self.sessions.load_session(cookie_val).await
            {
                self.sessions.inject_session_headers(session, ctx, &payload);
                return Ok(PluginAction::Continue);
            }
            if let Some(target) = return_to {
                Ok(self.start_login(target).await)
            } else {
                Ok(PluginAction::reject(
                    401,
                    "Unauthorized",
                    "未登录或 OIDC 会话已失效",
                ))
            }
        }))
    }
}

impl GatewayPluginWithConfig for OidcAuthPlugin {
    type Config = OidcAuthConfig;

    fn create_with_config(config: Self::Config) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        Self::create_with_config_and_context(config, &PluginBuildContext::default())
    }

    fn create_with_config_and_context(
        config: Self::Config,
        context: &PluginBuildContext,
    ) -> crate::PluginResult<Arc<dyn GatewayPlugin>> {
        let plugin = Self::from_config_and_context(config, context)
            .map_err(|error| crate::PluginError::validation(META.name, error))?;
        Ok(Arc::new(plugin))
    }
}

crate::register_plugin!(OidcAuthPlugin, galax_plugin_schema::oidc_auth::META);

fn build_session_backend(
    store: &OidcSessionStore,
    context: &PluginBuildContext,
) -> anyhow::Result<SessionBackend> {
    match store {
        OidcSessionStore::Cookie => Ok(SessionBackend::Cookie),
        OidcSessionStore::Redis {
            namespace,
            timeout_ms,
        } => {
            let redis = context.redis().ok_or_else(|| {
                anyhow::anyhow!("OidcAuth 配置为 Redis 会话模式，但网关未启用 Redis 连接池")
            })?;
            Ok(SessionBackend::Redis {
                redis,
                namespace: namespace.clone(),
                timeout: Duration::from_millis(*timeout_ms),
            })
        }
    }
}

type ParsedInjectionHeaders = (
    Vec<(String, http::header::HeaderName)>,
    Option<http::header::HeaderName>,
    Option<http::header::HeaderName>,
);

fn parse_injection_headers(config: &OidcAuthConfig) -> anyhow::Result<ParsedInjectionHeaders> {
    let mut inject_claims = Vec::with_capacity(config.inject_claims.len());
    for (claim, header) in &config.inject_claims {
        inject_claims.push((claim.clone(), parse_header_name(header, "OidcAuth 注入头")?));
    }
    let inject_access_token_header = config
        .inject_access_token_header
        .as_deref()
        .map(|h| parse_header_name(h, "OidcAuth access_token 注入头"))
        .transpose()?;
    let inject_id_token_header = config
        .inject_id_token_header
        .as_deref()
        .map(|h| parse_header_name(h, "OidcAuth id_token 注入头"))
        .transpose()?;
    Ok((
        inject_claims,
        inject_access_token_header,
        inject_id_token_header,
    ))
}

/// 防止 Open Redirect：仅允许以单一 `/` 开头的相对路径回跳。
fn sanitize_return_to(raw: &str) -> String {
    if raw.starts_with('/') && !raw.starts_with("//") && !raw.starts_with("/\\") {
        raw.to_string()
    } else {
        "/".to_string()
    }
}

/// 防范跨站强制登出（Logout CSRF）：
/// 1. 若浏览器发送了 `Sec-Fetch-Site: cross-site`，直接拒绝；
/// 2. 若 `Sec-Fetch-Dest` 为子资源（`image` / `iframe` / `script` / `style` / `audio` / `video` / `object` / `embed`），直接拒绝；
/// 3. 若携带 `Origin` 或 `Referer`，其主机必须与当前请求 `Host` 或配置的 `redirect_uri` 主机一致。
///
/// 提示：推荐前端优先使用 `POST` 发起登出；在缺失上述全部现代浏览器头时放行以兼容服务端/CLI 直接调用。
fn is_same_origin_logout_request(session: &Session, redirect_uri: &str) -> bool {
    let headers = &session.req_header().headers;
    if let Some(fetch_site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && fetch_site.eq_ignore_ascii_case("cross-site")
    {
        return false;
    }
    if let Some(fetch_dest) = headers.get("sec-fetch-dest").and_then(|v| v.to_str().ok())
        && matches!(
            fetch_dest.to_ascii_lowercase().as_str(),
            "image" | "iframe" | "script" | "style" | "audio" | "video" | "object" | "embed"
        )
    {
        return false;
    }
    let expected_host = headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| session.req_header().uri.host())
        .map(|h| h.split(':').next().unwrap_or(h))
        .filter(|h| !h.is_empty());
    let redirect_host = url::Url::parse(redirect_uri)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
    let matches_expected = |candidate: &str| -> bool {
        let Some(host) = url::Url::parse(candidate)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        else {
            return false;
        };
        expected_host.is_some_and(|exp| exp.eq_ignore_ascii_case(&host))
            || redirect_host.as_deref() == Some(host.as_str())
    };
    if let Some(origin) = headers.get(ORIGIN).and_then(|v| v.to_str().ok()) {
        return origin != "null" && matches_expected(origin);
    }
    if let Some(referer) = headers.get(REFERER).and_then(|v| v.to_str().ok()) {
        return matches_expected(referer);
    }
    true
}
