use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::context::{PluginCtx, PluginState, RequestCoreView};
use crate::impls::has_custom_auth_credentials;
use crate::impls::test_support::mock_session;
use crate::traits::GatewayPlugin;

/// 启动本地 HTTP 鉴权测试桩服务，返回 `http://127.0.0.1:<port>/check` 与调用计数。
async fn spawn_http_authz_stub(
    raw_response: &'static str,
    delay: Duration,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定测试 HTTP 监听端口失败");
    let addr = listener.local_addr().expect("读取本地监听地址失败");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let hits_inner = Arc::clone(&hits_bg);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                hits_inner.fetch_add(1, Ordering::SeqCst);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let _ = stream.write_all(raw_response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}/check"), hits, handle)
}

fn base_http_config(endpoint: String) -> ExtAuthzConfig {
    ExtAuthzConfig {
        endpoint,
        timeout_ms: 500,
        failure_mode_allow: false,
        status_on_error: 403,
        include_request_headers: vec!["authorization".to_string()],
        allowed_upstream_headers: vec!["x-user-id".to_string(), "x-tenant".to_string()],
        allowed_client_headers_on_deny: vec!["www-authenticate".to_string()],
        cache_ttl_secs: 0,
        cache_key_headers: vec!["authorization".to_string()],
        cache_include_method_path: true,
        cache_max_entries: 1000,
        max_response_body_bytes: 16 * 1024,
    }
}

#[tokio::test]
async fn http_allow_injects_only_whitelisted_headers_and_supports_cache() {
    let raw_resp = "HTTP/1.1 200 OK\r\n\
        X-User-Id: u-42\r\n\
        X-Tenant: acme\r\n\
        X-Evil-Header: blocked\r\n\
        Content-Length: 0\r\n\
        Connection: close\r\n\r\n";
    let (endpoint, hits, server_handle) = spawn_http_authz_stub(raw_resp, Duration::ZERO).await;

    let mut cfg = base_http_config(endpoint);
    cfg.cache_ttl_secs = 30;
    let plugin = ExtAuthzPlugin::from_config(&cfg).expect("构建 ExtAuthz HTTP 插件应成功");

    // 第一次请求命中外部服务
    let mut session1 = mock_session(
        b"GET /orders HTTP/1.1\r\nHost: api.local\r\nAuthorization: Bearer tok-1\r\n\r\n",
    )
    .await;
    let mut state1 = PluginState::default();
    let mut ctx1 = PluginCtx::new(RequestCoreView::default(), &mut state1);
    let act1 = plugin
        .request_filter(&mut session1, &mut ctx1)
        .resolve()
        .await
        .expect("鉴权执行不应报错");
    assert!(matches!(act1, PluginAction::Continue));
    assert!(has_custom_auth_credentials(&ctx1));
    assert_eq!(
        session1
            .req_header()
            .headers
            .get("x-user-id")
            .and_then(|v| v.to_str().ok()),
        Some("u-42")
    );
    assert!(
        session1.req_header().headers.get("x-evil-header").is_none(),
        "未在 allowed_upstream_headers 中的头必须被过滤"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // 第二次相同凭据与路径请求命中本地缓存，不再调用外部服务
    let mut session2 = mock_session(
        b"GET /orders HTTP/1.1\r\nHost: api.local\r\nAuthorization: Bearer tok-1\r\n\r\n",
    )
    .await;
    let mut state2 = PluginState::default();
    let mut ctx2 = PluginCtx::new(RequestCoreView::default(), &mut state2);
    let act2 = plugin
        .request_filter(&mut session2, &mut ctx2)
        .resolve()
        .await
        .expect("命中缓存应直接放行");
    assert!(matches!(act2, PluginAction::Continue));
    assert_eq!(
        session2
            .req_header()
            .headers
            .get("x-tenant")
            .and_then(|v| v.to_str().ok()),
        Some("acme")
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "缓存命中期间不应重复调用外部鉴权服务"
    );

    server_handle.abort();
}

#[tokio::test]
async fn http_deny_propagates_status_body_and_whitelisted_headers() {
    let raw_resp = "HTTP/1.1 401 Unauthorized\r\n\
        WWW-Authenticate: Bearer realm=\"galax\"\r\n\
        X-Internal-Secret: hide-me\r\n\
        Content-Length: 13\r\n\
        Connection: close\r\n\r\n\
        token expired";
    let (endpoint, _hits, server_handle) = spawn_http_authz_stub(raw_resp, Duration::ZERO).await;

    let plugin = ExtAuthzPlugin::from_config(&base_http_config(endpoint)).expect("构建插件应成功");
    let mut session =
        mock_session(b"GET /secret HTTP/1.1\r\nHost: api.local\r\nAuthorization: bad\r\n\r\n")
            .await;
    let mut state = PluginState::default();
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut state);

    let action = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await
        .expect("拒绝决策应正常返回 ShortCircuit");
    match action {
        PluginAction::ShortCircuit {
            status,
            body,
            headers,
            ..
        } => {
            assert_eq!(status, 401);
            assert_eq!(body.as_ref(), b"token expired");
            let hdrs = headers.expect("拒绝响应头白名单应透传");
            assert_eq!(hdrs.len(), 1);
            assert_eq!(hdrs[0].0.as_str(), "www-authenticate");
        }
        other => panic!("期望 ShortCircuit(401)，实际得到 {other:?}"),
    }

    server_handle.abort();
}

#[tokio::test]
async fn http_timeout_respects_failure_mode_allow_policy() {
    let raw_resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let (endpoint, _hits, server_handle) =
        spawn_http_authz_stub(raw_resp, Duration::from_millis(200)).await;

    // 1. Fail-Closed：超时返回 status_on_error (503)
    let mut closed_cfg = base_http_config(endpoint.clone());
    closed_cfg.timeout_ms = 30;
    closed_cfg.failure_mode_allow = false;
    closed_cfg.status_on_error = 503;
    let closed_plugin = ExtAuthzPlugin::from_config(&closed_cfg).expect("构建插件应成功");

    let mut s1 = mock_session(b"GET /slow HTTP/1.1\r\nHost: api.local\r\n\r\n").await;
    let mut st1 = PluginState::default();
    let mut c1 = PluginCtx::new(RequestCoreView::default(), &mut st1);
    let act1 = closed_plugin
        .request_filter(&mut s1, &mut c1)
        .resolve()
        .await
        .expect("Fail-Closed 应返回 ShortCircuit");
    assert!(matches!(
        act1,
        PluginAction::ShortCircuit { status: 503, .. }
    ));

    // 2. Fail-Open：超时降级放行
    let mut open_cfg = base_http_config(endpoint);
    open_cfg.timeout_ms = 30;
    open_cfg.failure_mode_allow = true;
    let open_plugin = ExtAuthzPlugin::from_config(&open_cfg).expect("构建插件应成功");

    let mut s2 = mock_session(b"GET /slow HTTP/1.1\r\nHost: api.local\r\n\r\n").await;
    let mut st2 = PluginState::default();
    let mut c2 = PluginCtx::new(RequestCoreView::default(), &mut st2);
    let act2 = open_plugin
        .request_filter(&mut s2, &mut c2)
        .resolve()
        .await
        .expect("Fail-Open 超时应放行");
    assert!(matches!(act2, PluginAction::Continue));

    server_handle.abort();
}
