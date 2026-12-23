use super::*;
use crate::context::{PluginState, RequestCoreView};

fn parse_query_value(query: &str, name: &str) -> Option<String> {
    query_values(query, name, false)
        .next()
        .map(std::borrow::Cow::into_owned)
}
use crate::impls::{rebuild_uri_with_query, strip_query_keys};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::json;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 构造一个 HS256 + 注入 sub 的测试插件
fn make_hs256_plugin(secret: &str) -> JwtPlugin {
    JwtPlugin::new(JwtConfig {
        algorithm: "HS256".to_string(),
        secret: Some(secret.to_string()),
        public_key: None,
        header_name: None,
        token_prefix: None,
        query_name: None,
        issuer: None,
        audience: None,
        leeway_seconds: Some(60),
        require_exp: true,
        inject_claims: Some(
            [("sub".to_string(), "X-Consumer".to_string())]
                .into_iter()
                .collect(),
        ),
        hide_credentials: true,
    })
    .unwrap()
}

fn encode_hs256(secret: &str, claims: &Value) -> String {
    encode(
        &Header::new(Algorithm::HS256),
        claims,
        &EncodingKey::from_secret(secret.as_bytes()).unwrap(),
    )
    .unwrap()
}

#[test]
fn valid_hs256_token_decodes() {
    let plugin = make_hs256_plugin("s3cret-s3cret-s3cret");
    let claims = json!({ "sub": "alice", "exp": now_secs() + 300 });
    let token = encode_hs256("s3cret-s3cret-s3cret", &claims);
    let (key, validation) = plugin.standard_key_and_validation();
    let data = decode::<Value>(&token, key, validation).unwrap();
    assert_eq!(
        data.claims.get("sub").and_then(|v| v.as_str()),
        Some("alice")
    );
}

#[test]
fn fast_path_ignored_any_decodes() {
    let plugin = JwtPlugin::new(JwtConfig {
        algorithm: "HS256".to_string(),
        secret: Some("s3cret-s3cret-s3cret".to_string()),
        public_key: None,
        header_name: None,
        token_prefix: None,
        query_name: None,
        issuer: None,
        audience: None,
        leeway_seconds: Some(60),
        require_exp: true,
        inject_claims: None,
        hide_credentials: true,
    })
    .unwrap();
    let claims = json!({ "sub": "bob", "exp": now_secs() + 300 });
    let token = encode_hs256("s3cret-s3cret-s3cret", &claims);
    let (key, validation) = plugin.standard_key_and_validation();
    assert!(decode::<serde::de::IgnoredAny>(&token, key, validation).is_ok());
}

#[test]
fn expired_token_rejected() {
    let plugin = make_hs256_plugin("s3cret-s3cret-s3cret");
    // 5 分钟前过期,leeway 60s 不足以挽救
    let claims = json!({ "sub": "alice", "exp": now_secs() - 300 });
    let token = encode_hs256("s3cret-s3cret-s3cret", &claims);
    let (key, validation) = plugin.standard_key_and_validation();
    let err = decode::<Value>(&token, key, validation).unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::ExpiredSignature));
}

#[test]
fn wrong_secret_rejected() {
    let plugin = make_hs256_plugin("correct-correct-correct");
    let claims = json!({ "sub": "alice", "exp": now_secs() + 300 });
    let token = encode_hs256("wrong", &claims);
    let (key, validation) = plugin.standard_key_and_validation();
    let err = decode::<Value>(&token, key, validation).unwrap_err();
    assert!(matches!(err.kind(), ErrorKind::InvalidSignature));
}

#[test]
fn claim_to_header_value_conversion() {
    assert_eq!(claim_to_header_value(&json!("x")), Some("x".to_string()));
    assert_eq!(claim_to_header_value(&json!(42)), Some("42".to_string()));
    assert_eq!(
        claim_to_header_value(&json!(["a", "b"])),
        Some("a,b".to_string())
    );
    assert_eq!(claim_to_header_value(&json!(null)), None);
}

#[test]
fn parse_query_value_extracts() {
    assert_eq!(
        parse_query_value("a=1&token=xyz&b=2", "token"),
        Some("xyz".to_string())
    );
    assert_eq!(parse_query_value("a=1", "token"), None);
}

/// 回归:query 凭证剥离只剔除 token 参数,其余参数**按原始字节保留**
/// (不整体重编码——重编码会改变签名类插件的验签材料)。
#[test]
fn test_strip_query_param() {
    assert_eq!(
        strip_query_keys("token=abc&foo=bar%20baz", &["token".to_string()]).as_deref(),
        Some("foo=bar%20baz"),
        "其余参数必须保留原始字节(不重编码)"
    );
    assert_eq!(strip_query_keys("foo=bar", &["token".to_string()]), None);
    assert_eq!(
        strip_query_keys("token=abc", &["token".to_string()]).as_deref(),
        Some("")
    );
}

/// 回归:query 凭证值须「先解码后 trim」(与 api_key 同口径)。
/// 若 trim 在解码前，`?token=%20abc%20`(percent 编码的空格)解码出
/// " abc ",验签必失败;解码后 trim 应得到 "abc"。
#[test]
fn test_parse_query_value_decodes_then_trims() {
    assert_eq!(
        parse_query_value("token=%20abc%20&x=1", "token").as_deref(),
        Some("abc")
    );
    // 未编码空白同样 trim
    assert_eq!(
        parse_query_value("token=  abc  ", "token").as_deref(),
        Some("abc")
    );
    // 解码后为空(纯空白)不返回
    assert!(parse_query_value("token=%20%20", "token").is_none());
    // 正常值不受影响
    assert_eq!(
        parse_query_value("token=eyJhbGciOiJIUzI1NiJ9&x=1", "token").as_deref(),
        Some("eyJhbGciOiJIUzI1NiJ9")
    );
}

/// 回归:token 剥离后的 URI 重建保留 scheme/authority/path。
#[test]
fn test_rebuild_uri_with_query_keeps_authority() {
    let uri: http::Uri = "http://gw.example.com/pets?token=abc&status=ok"
        .parse()
        .unwrap();
    let rebuilt = rebuild_uri_with_query(&uri, "status=ok").unwrap();
    assert_eq!(rebuilt.to_string(), "http://gw.example.com/pets?status=ok");
    let rebuilt = rebuild_uri_with_query(&uri, "").unwrap();
    assert_eq!(rebuilt.to_string(), "http://gw.example.com/pets");
}

#[tokio::test]
async fn test_jwt_inject_non_ascii_claims() {
    use jsonwebtoken::{EncodingKey, Header, encode};

    let secret = "12345678901234567890";
    let mut claims = serde_json::Map::new();
    claims.insert("sub".to_string(), json!("1001"));
    claims.insert("name".to_string(), json!("张三"));

    let token = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()).unwrap(),
    )
    .unwrap();

    let mut inject = HashMap::new();
    inject.insert("name".to_string(), "x-user-name".to_string());
    inject.insert("sub".to_string(), "x-user-id".to_string());

    let config = JwtConfig {
        secret: Some(secret.to_string()),
        public_key: None,
        algorithm: "HS256".to_string(),
        header_name: Some("Authorization".to_string()),
        token_prefix: Some("Bearer ".to_string()),
        query_name: None,
        issuer: None,
        audience: None,
        leeway_seconds: None,
        require_exp: false,
        inject_claims: Some(inject),
        hide_credentials: false,
    };

    let plugin = JwtPlugin::new(config).unwrap();

    let req_str = format!(
        "GET /test HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\r\n",
        token
    );
    let mut session = crate::impls::test_support::mock_session(req_str.as_bytes()).await;

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);

    let act = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert_eq!(act, PluginAction::Continue);

    let headers = &session.req_header().headers;
    assert_eq!(headers.get("x-user-id").unwrap(), "1001");
    // 中文经过 percent-encode 保护注入 (BUG-4)
    assert_eq!(headers.get("x-user-name").unwrap(), "%E5%BC%A0%E4%B8%89");
}

#[tokio::test]
async fn test_extract_token_caps_query_candidates_to_prevent_dos() {
    let config = JwtConfig {
        secret: Some("super-secret-key".to_string()),
        public_key: None,
        algorithm: "HS256".to_string(),
        header_name: Some("Authorization".to_string()),
        token_prefix: Some("Bearer ".to_string()),
        query_name: Some("token".to_string()),
        issuer: None,
        audience: None,
        leeway_seconds: None,
        require_exp: false,
        inject_claims: None,
        hide_credentials: false,
    };
    let plugin = JwtPlugin::new(config).unwrap();

    let params: Vec<String> = (0..50).map(|i| format!("token=invalid_{i}")).collect();
    let req_str = format!(
        "GET /test?{} HTTP/1.1\r\nHost: localhost\r\n\r\n",
        params.join("&")
    );

    let mut session = crate::impls::test_support::mock_session(req_str.as_bytes()).await;

    let candidates = extract_token(
        &session,
        &plugin.header_name,
        &plugin.token_prefix,
        &plugin.query_name,
    );
    assert_eq!(
        candidates.len(),
        MAX_TOKEN_CANDIDATES,
        "候选令牌数应被严格截断为 MAX_TOKEN_CANDIDATES"
    );

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    let act = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert!(matches!(
        act,
        PluginAction::ShortCircuit { status: 401, .. }
    ));
}

#[tokio::test]
async fn test_invalid_header_token_falls_back_to_query_candidate() {
    let secret = "fallback-secret-key-0123456789";
    let config = JwtConfig {
        secret: Some(secret.to_string()),
        public_key: None,
        algorithm: "HS256".to_string(),
        header_name: Some("Authorization".to_string()),
        token_prefix: Some("Bearer ".to_string()),
        query_name: Some("token".to_string()),
        issuer: None,
        audience: None,
        leeway_seconds: Some(60),
        require_exp: true,
        inject_claims: None,
        hide_credentials: true,
    };
    let plugin = JwtPlugin::new(config).unwrap();
    let token = encode_hs256(secret, &json!({ "sub": "alice", "exp": now_secs() + 300 }));
    let req_str = format!(
        "GET /test?token={token} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer invalid.jwt.value\r\n\r\n"
    );
    let mut session = crate::impls::test_support::mock_session(req_str.as_bytes()).await;
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    let act = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert_eq!(act, PluginAction::Continue);
    assert!(
        session
            .req_header()
            .uri
            .query()
            .is_none_or(|q| !q.contains("token=")),
        "query 中的有效 token 验签成功后应被剥离"
    );
}

#[tokio::test]
async fn test_jwt_rejects_unknown_crit_header_and_type_confused_claims() {
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    let secret = "super-secret-key-for-v12-security-tests";
    let config = JwtConfig {
        secret: Some(secret.to_string()),
        public_key: None,
        algorithm: "HS256".to_string(),
        header_name: Some("Authorization".to_string()),
        token_prefix: Some("Bearer ".to_string()),
        query_name: None,
        issuer: Some("galax-issuer".to_string()),
        audience: Some("galax-audience".to_string()),
        leeway_seconds: None,
        require_exp: false,
        inject_claims: None,
        hide_credentials: false,
    };
    let plugin = JwtPlugin::new(config).unwrap();

    // 1. 构造带合法 HMAC 签名但包含未知 crit 关键扩展头的 Token，验证会被拒绝
    let header_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(r#"{"alg":"HS256","typ":"JWT","crit":["x-unknown-ext"]}"#);
    let claims_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(r#"{"sub":"alice","iss":"galax-issuer","aud":"galax-audience"}"#);
    let signing_input = format!("{header_b64}.{claims_b64}");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(signing_input.as_bytes());
    let sig_b64 =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    let crit_token = format!("{signing_input}.{sig_b64}");

    let req_crit = format!(
        "GET /test HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {crit_token}\r\n\r\n"
    );
    let mut session = crate::impls::test_support::mock_session(req_crit.as_bytes()).await;
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    let act = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert!(
        matches!(act, PluginAction::ShortCircuit { status: 401, .. }),
        "包含未知 crit 扩展头的 Token 必须被拒绝"
    );

    // 2. 构造 iss 类型混淆（数值替代字符串）的合法签名 Token，验证会被拒绝
    let confused_claims = serde_json::json!({
        "sub": "alice",
        "iss": 12345,
        "aud": "galax-audience"
    });
    let confused_token = encode(
        &Header::default(),
        &confused_claims,
        &EncodingKey::from_secret(secret.as_bytes()).unwrap(),
    )
    .unwrap();
    let req_confused = format!(
        "GET /test HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {confused_token}\r\n\r\n"
    );
    let mut session = crate::impls::test_support::mock_session(req_confused.as_bytes()).await;
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    let act = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .unwrap();
    assert!(
        matches!(act, PluginAction::ShortCircuit { status: 401, .. }),
        "声明类型混淆的 Token 必须被拒绝"
    );
}

#[test]
fn test_jwt_rejects_empty_and_weak_hmac_secret() {
    for weak_secret in ["", "short-key"] {
        let config = JwtConfig {
            secret: Some(weak_secret.to_string()),
            public_key: None,
            algorithm: "HS256".to_string(),
            header_name: None,
            token_prefix: None,
            query_name: None,
            issuer: None,
            audience: None,
            leeway_seconds: None,
            require_exp: false,
            inject_claims: None,
            hide_credentials: false,
        };
        assert!(
            JwtPlugin::new(config).is_err(),
            "空密钥或过短 HMAC 密钥 [{weak_secret}] 必须被拒绝"
        );
    }
}
