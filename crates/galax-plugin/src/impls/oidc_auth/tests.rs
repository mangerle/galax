use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use serde_json::json;

use super::*;
use crate::context::{PluginState, RequestCoreView};
use crate::redis::{RedisFuture, RedisRateLimitReply, RedisScript, RedisService};

/// 纯内存 Mock Redis，验证 OIDC 有状态会话存储与登出销毁。
struct InMemoryRedis {
    data: DashMap<String, String>,
}

impl InMemoryRedis {
    fn new() -> Self {
        Self {
            data: DashMap::new(),
        }
    }
}

impl RedisService for InMemoryRedis {
    fn key_prefix(&self) -> &str {
        "galax:"
    }

    fn is_connected(&self) -> bool {
        true
    }

    fn get<'a>(&'a self, key: &'a str, _timeout: Duration) -> RedisFuture<'a, Option<String>> {
        let val = self.data.get(key).map(|v| v.value().clone());
        Box::pin(async move { Ok(val) })
    }

    fn set_ex<'a>(
        &'a self,
        key: &'a str,
        value: &'a str,
        _ttl: Duration,
        _timeout: Duration,
    ) -> RedisFuture<'a, ()> {
        self.data.insert(key.to_string(), value.to_string());
        Box::pin(async { Ok(()) })
    }

    fn del<'a>(&'a self, key: &'a str, _timeout: Duration) -> RedisFuture<'a, bool> {
        let removed = self.data.remove(key).is_some();
        Box::pin(async move { Ok(removed) })
    }

    fn eval_rate_limit<'a>(
        &'a self,
        _script: RedisScript<'a>,
        _key: &'a str,
        _args: &'a [i64],
        _timeout: Duration,
    ) -> RedisFuture<'a, RedisRateLimitReply> {
        Box::pin(async { Ok(RedisRateLimitReply::Allowed { remaining: 10 }) })
    }
    fn eval_i64_script<'a>(
        &'a self,
        _script: RedisScript<'a>,
        _key: &'a str,
        _args: &'a [i64],
        _timeout: Duration,
    ) -> RedisFuture<'a, Vec<i64>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

fn base_config() -> OidcAuthConfig {
    OidcAuthConfig {
        issuer: "https://idp.example.com".to_string(),
        client_id: "galax-app".to_string(),
        client_secret: "super-secret-client".into(),
        redirect_uri: "https://app.example.com/__galax/oidc/callback".to_string(),
        callback_path: "/__galax/oidc/callback".to_string(),
        logout_path: Some("/__galax/oidc/logout".to_string()),
        post_logout_redirect_uri: Some("https://app.example.com/signed-out".to_string()),
        scopes: vec!["openid".to_string(), "email".to_string()],
        session_secret: "0123456789abcdef0123456789abcdef".into(),
        session_store: OidcSessionStore::Cookie,
        cookie_name: "galax_oidc_session".to_string(),
        cookie_secure: true,
        cookie_same_site: OidcSameSite::Lax,
        cookie_domain: None,
        session_ttl_secs: 3600,
        transaction_ttl_secs: 300,
        unauth_action: OidcUnauthAction::Auto,
        token_auth_method: OidcTokenAuthMethod::ClientSecretBasic,
        pkce_enabled: true,
        jwks_cache_ttl_secs: 3600,
        discovery_timeout_ms: 5000,
        allow_plain_http: false,
        inject_claims: BTreeMap::from([("sub".to_string(), "X-User-Id".to_string())]),
        inject_access_token_header: None,
        inject_id_token_header: None,
        exclude_paths: vec!["/public/*".to_string(), "/health".to_string()],
        authorization_endpoint: Some("https://idp.example.com/auth".to_string()),
        token_endpoint: Some("https://idp.example.com/token".to_string()),
        jwks_uri: Some("https://idp.example.com/jwks".to_string()),
        end_session_endpoint: None,
        sm2_public_key: None,
    }
}

#[test]
fn cipher_roundtrip_and_tamper_rejection() {
    let cipher = SessionCipher::from_secret("0123456789abcdef0123456789abcdef").unwrap();
    let sealed = cipher.seal(br#"{"sub":"alice"}"#).unwrap();
    let opened = cipher.open(&sealed).unwrap();
    assert_eq!(opened, br#"{"sub":"alice"}"#);

    let mut tampered = sealed.clone();
    tampered.push('A');
    assert!(cipher.open(&tampered).is_err(), "篡改后的密文必须解密失败");
}

#[test]
fn sanitize_return_to_blocks_open_redirects() {
    assert_eq!(sanitize_return_to("/dashboard?tab=1"), "/dashboard?tab=1");
    assert_eq!(sanitize_return_to("https://evil.com"), "/");
    assert_eq!(sanitize_return_to("//evil.com"), "/");
    assert_eq!(sanitize_return_to("/\\evil.com"), "/");
}

#[tokio::test]
async fn unauth_browser_redirects_with_pkce_and_api_returns_401() {
    let plugin =
        OidcAuthPlugin::from_config_and_context(base_config(), &PluginBuildContext::default())
            .expect("构建 OidcAuth 插件应成功");

    // 1. 排除路径直接放行
    let mut s_pub = crate::impls::test_support::mock_session(
        b"GET /public/logo.png HTTP/1.1\r\nHost: app.example.com\r\n\r\n",
    )
    .await;
    let mut st = PluginState::default();
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
    assert!(matches!(
        plugin
            .request_filter(&mut s_pub, &mut ctx)
            .resolve()
            .await
            .unwrap(),
        PluginAction::Continue
    ));

    // 2. API 请求返回 401
    let mut s_api = crate::impls::test_support::mock_session(
        b"GET /api/orders HTTP/1.1\r\nHost: app.example.com\r\nAccept: application/json\r\n\r\n",
    )
    .await;
    let mut st = PluginState::default();
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
    assert!(matches!(
        plugin
            .request_filter(&mut s_api, &mut ctx)
            .resolve()
            .await
            .unwrap(),
        PluginAction::ShortCircuit { status: 401, .. }
    ));

    // 3. 浏览器导航请求 302 跳转至授权端点并附带 PKCE S256 与事务 Cookie
    let mut s_html = crate::impls::test_support::mock_session(
        b"GET /dashboard HTTP/1.1\r\nHost: app.example.com\r\nAccept: text/html\r\n\r\n",
    )
    .await;
    let mut st = PluginState::default();
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
    match plugin
        .request_filter(&mut s_html, &mut ctx)
        .resolve()
        .await
        .unwrap()
    {
        PluginAction::ShortCircuit {
            status: 302,
            headers: Some(headers),
            ..
        } => {
            let loc = headers
                .iter()
                .find(|(k, _)| k == LOCATION)
                .expect("应携带 Location")
                .1
                .to_str()
                .unwrap();
            assert!(loc.starts_with("https://idp.example.com/auth?"));
            assert!(loc.contains("code_challenge_method=S256"));
            assert!(loc.contains("state="));
            assert!(loc.contains("nonce="));
            let set_cookie = headers
                .iter()
                .find(|(k, _)| k == SET_COOKIE)
                .expect("应写入事务 Cookie")
                .1
                .to_str()
                .unwrap();
            assert!(set_cookie.contains("galax_oidc_session_tx="));
            assert!(set_cookie.contains("HttpOnly"));
            assert!(set_cookie.contains("Secure"));
        }
        other => panic!("期望 302 重定向，实际: {other:?}"),
    }
}

#[tokio::test]
async fn stateless_cookie_session_injects_claims_and_strips_spoofed_header() {
    let plugin =
        OidcAuthPlugin::from_config_and_context(base_config(), &PluginBuildContext::default())
            .expect("构建 OidcAuth 插件应成功");
    let payload = OidcSessionPayload {
        claims: json!({ "sub": "alice-123" }),
        access_token: None,
        id_token: None,
        exp: now_unix_secs() + 600,
    };
    let cookie_val = plugin
        .sessions
        .save_session(&payload)
        .await
        .expect("加密会话应成功");
    let raw = format!(
        "GET /api/me HTTP/1.1\r\nHost: app.example.com\r\nX-User-Id: spoofed\r\nCookie: galax_oidc_session={cookie_val}\r\n\r\n"
    );
    let mut session = crate::impls::test_support::mock_session(raw.as_bytes()).await;
    let mut st = PluginState::default();
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
    let action = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert!(matches!(action, PluginAction::Continue));
    assert_eq!(
        session
            .req_header()
            .headers
            .get("x-user-id")
            .and_then(|v| v.to_str().ok()),
        Some("alice-123"),
        "必须剥离伪造头并注入已验签 claim"
    );
}

#[tokio::test]
async fn redis_stateful_session_roundtrip_and_logout_cleanup() {
    let redis = Arc::new(InMemoryRedis::new());
    let mut cfg = base_config();
    cfg.session_store = OidcSessionStore::Redis {
        namespace: "corp".to_string(),
        timeout_ms: 100,
    };
    let build_ctx = PluginBuildContext::default().with_redis(redis.clone());
    let plugin = OidcAuthPlugin::from_config_and_context(cfg, &build_ctx)
        .expect("构建 Redis 模式插件应成功");

    let payload = OidcSessionPayload {
        claims: json!({ "sub": "bob-999" }),
        access_token: Some("a".repeat(5000)),
        id_token: Some("id-tok".to_string()),
        exp: now_unix_secs() + 600,
    };
    let sid = plugin
        .sessions
        .save_session(&payload)
        .await
        .expect("大体积 Token 应成功写入 Redis");
    assert_eq!(redis.data.len(), 1);

    let logout_req = format!(
        "GET /__galax/oidc/logout HTTP/1.1\r\nHost: app.example.com\r\nCookie: galax_oidc_session={sid}\r\n\r\n"
    );
    let mut s_logout = crate::impls::test_support::mock_session(logout_req.as_bytes()).await;
    let mut st = PluginState::default();
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
    let action = plugin
        .request_filter(&mut s_logout, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert!(matches!(
        action,
        PluginAction::ShortCircuit { status: 302, .. }
    ));
    assert!(redis.data.is_empty(), "登出必须同步删除 Redis 会话");
}

#[tokio::test]
async fn logout_rejects_cross_origin_csrf_requests() {
    let redis = Arc::new(InMemoryRedis::new());
    let mut cfg = base_config();
    cfg.session_store = OidcSessionStore::Redis {
        namespace: "csrf".to_string(),
        timeout_ms: 100,
    };
    let build_ctx = PluginBuildContext::default().with_redis(redis.clone());
    let plugin = OidcAuthPlugin::from_config_and_context(cfg, &build_ctx)
        .expect("构建 Redis 模式插件应成功");
    let payload = OidcSessionPayload {
        claims: json!({ "sub": "alice" }),
        access_token: None,
        id_token: None,
        exp: now_unix_secs() + 600,
    };
    let sid = plugin
        .sessions
        .save_session(&payload)
        .await
        .expect("写入 Redis 会话应成功");

    for raw in [
        format!(
            "GET /__galax/oidc/logout HTTP/1.1\r\nHost: app.example.com\r\nOrigin: https://evil.example\r\nCookie: galax_oidc_session={sid}\r\n\r\n"
        ),
        format!(
            "GET /__galax/oidc/logout HTTP/1.1\r\nHost: app.example.com\r\nSec-Fetch-Site: cross-site\r\nCookie: galax_oidc_session={sid}\r\n\r\n"
        ),
        format!(
            "GET /__galax/oidc/logout HTTP/1.1\r\nHost: app.example.com\r\nSec-Fetch-Dest: image\r\nCookie: galax_oidc_session={sid}\r\n\r\n"
        ),
    ] {
        let mut s = crate::impls::test_support::mock_session(raw.as_bytes()).await;
        let mut st = PluginState::default();
        let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut st);
        let action = plugin
            .request_filter(&mut s, &mut ctx)
            .resolve()
            .await
            .unwrap();
        assert!(
            matches!(action, PluginAction::ShortCircuit { status: 403, .. }),
            "跨站登出必须被 403 拒绝: {action:?}"
        );
        assert_eq!(redis.data.len(), 1, "跨站登出不得删除 Redis 会话");
    }
}

#[test]
fn resolve_logout_redirect_appends_rp_initiated_params() {
    let mut cfg = base_config();
    cfg.end_session_endpoint = Some("https://idp.example.com/logout".to_string());
    let plugin = OidcAuthPlugin::from_config_and_context(cfg, &PluginBuildContext::default())
        .expect("构建 OidcAuth 插件应成功");
    let target = plugin.resolve_logout_redirect(Some("id-hint-xyz"));
    assert!(target.starts_with("https://idp.example.com/logout?"));
    assert!(target.contains("client_id=galax-app"));
    assert!(target.contains("id_token_hint=id-hint-xyz"));
    assert!(target.contains("post_logout_redirect_uri="));
}

#[test]
fn jwks_seed_allows_plugin_metadata_and_schema_registration() {
    assert!(
        galax_plugin_schema::find_plugin_schema("OidcAuth")
            .expect("OidcAuth schema 应已注册")
            .meta
            .is_security_sensitive()
    );
}
