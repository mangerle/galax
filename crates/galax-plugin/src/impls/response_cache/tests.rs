use super::*;
use crate::context::{PluginCtx, PluginState, RequestCoreView};
use crate::traits::GatewayPlugin;
use bytes::Bytes;
use pingora::http::ResponseHeader;
use std::time::Instant;

#[test]
fn test_response_cache_config_deserialization() {
    let json = serde_json::json!({
        "default_ttl_secs": 60,
        "max_entries": 5000,
        "max_memory_bytes": 104857600,
        "max_body_size": 524288,
        "cacheable_status": [200, 301],
        "cacheable_methods": ["GET", "HEAD"],
        "vary_query": true,
        "vary_headers": ["X-User", "Accept-Language"]
    });
    let config: ResponseCacheConfig = serde_json::from_value(json).unwrap();
    assert_eq!(config.default_ttl_secs, 60);
    assert_eq!(config.max_entries, 5000);
    assert_eq!(config.max_memory_bytes, 104857600);
    assert_eq!(config.max_body_size, 524288);
    assert_eq!(config.cacheable_status, vec![200, 301]);
    assert_eq!(config.cacheable_methods, vec!["GET", "HEAD"]);
    assert!(config.vary_query);
    assert_eq!(config.vary_headers, vec!["X-User", "Accept-Language"]);

    let plugin = ResponseCachePlugin::new(config);
    assert!(plugin.is_ok());
}

#[test]
fn test_cache_key_generation_and_sorting() {
    let config = ResponseCacheConfig {
        default_ttl_secs: 60,
        max_entries: 100,
        max_memory_bytes: 1024 * 1024,
        max_body_size: 1024,
        cacheable_status: vec![200],
        cacheable_methods: vec!["GET".to_string()],
        vary_query: true,
        vary_headers: vec![],
    };
    let plugin = ResponseCachePlugin::new(config).unwrap();

    let key1 = plugin.build_cache_key(
        Some("example.com"),
        "get",
        "/api/items",
        Some("page=1&limit=10"),
        None,
    );
    let key2 = plugin.build_cache_key(
        Some("example.com"),
        "GET",
        "/api/items",
        Some("limit=10&page=1"),
        None,
    );
    let key3 = plugin.build_cache_key(
        Some("other.com"),
        "GET",
        "/api/items",
        Some("limit=10&page=1"),
        None,
    );
    assert_eq!(key1, key2);
    assert_eq!(key1.as_str(), "example.com:GET:/api/items?limit=10&page=1");
    assert_ne!(key1, key3);
}

#[test]
fn test_scoped_cache_key_isolated_by_route() {
    let config = ResponseCacheConfig {
        default_ttl_secs: 60,
        max_entries: 100,
        max_memory_bytes: 1024 * 1024,
        max_body_size: 1024,
        cacheable_status: vec![200],
        cacheable_methods: vec!["GET".to_string()],
        vary_query: true,
        vary_headers: vec![],
    };
    let plugin = ResponseCachePlugin::new(config).unwrap();

    let key_a = plugin.build_scoped_cache_key(
        "route-a",
        Some("example.com"),
        "GET",
        "/api/items",
        None,
        None,
    );
    let key_b = plugin.build_scoped_cache_key(
        "route-b",
        Some("example.com"),
        "GET",
        "/api/items",
        None,
        None,
    );

    assert_ne!(key_a, key_b, "不同路由不得共享同一缓存条目");
}

#[test]
fn test_cache_key_vary_headers() {
    let config = ResponseCacheConfig {
        default_ttl_secs: 60,
        max_entries: 100,
        max_memory_bytes: 1024 * 1024,
        max_body_size: 1024,
        cacheable_status: vec![200],
        cacheable_methods: vec!["GET".to_string()],
        vary_query: true,
        vary_headers: vec!["X-User".to_string(), "X-Tenant-Id".to_string()],
    };
    let plugin = ResponseCachePlugin::new(config).unwrap();

    let mut headers_alice = http::HeaderMap::new();
    headers_alice.insert("X-User", "alice".parse().unwrap());
    headers_alice.insert("X-Tenant-Id", "100".parse().unwrap());

    let mut headers_bob = http::HeaderMap::new();
    headers_bob.insert("X-User", "bob".parse().unwrap());
    headers_bob.insert("X-Tenant-Id", "100".parse().unwrap());

    let key_alice = plugin.build_cache_key(
        Some("example.com"),
        "GET",
        "/api/user/info",
        None,
        Some(&headers_alice),
    );
    let key_bob = plugin.build_cache_key(
        Some("example.com"),
        "GET",
        "/api/user/info",
        None,
        Some(&headers_bob),
    );
    let key_no_user =
        plugin.build_cache_key(Some("example.com"), "GET", "/api/user/info", None, None);

    assert_eq!(
        key_alice.as_str(),
        "example.com:GET:/api/user/info#x-user=alice&x-tenant-id=100"
    );
    assert_eq!(
        key_bob.as_str(),
        "example.com:GET:/api/user/info#x-user=bob&x-tenant-id=100"
    );
    assert_eq!(key_no_user.as_str(), "example.com:GET:/api/user/info");
    assert_ne!(
        key_alice, key_bob,
        "不同用户 Header 必须生成不同的 Cache Key"
    );
}

#[test]
fn test_parse_cache_control() {
    // no-store 不可缓存
    let (cacheable, _) = ResponseCachePlugin::parse_cache_control(Some("no-store"), 300);
    assert!(!cacheable);

    // private 不可缓存
    let (cacheable, _) =
        ResponseCachePlugin::parse_cache_control(Some("private, max-age=3600"), 300);
    assert!(!cacheable);

    // no-cache 不可直接复用缓存
    let (cacheable, _) =
        ResponseCachePlugin::parse_cache_control(Some("no-cache, max-age=3600"), 300);
    assert!(!cacheable);

    // max-age 正确解析
    let (cacheable, ttl) =
        ResponseCachePlugin::parse_cache_control(Some("public, max-age=120"), 300);
    assert!(cacheable);
    assert_eq!(ttl, Duration::from_secs(120));

    // s-maxage 优先解析
    let (cacheable, ttl) =
        ResponseCachePlugin::parse_cache_control(Some("public, max-age=120, s-maxage=600"), 300);
    assert!(cacheable);
    assert_eq!(ttl, Duration::from_secs(600));

    // 缺省回退
    let (cacheable, ttl) = ResponseCachePlugin::parse_cache_control(None, 300);
    assert!(cacheable);
    assert_eq!(ttl, Duration::from_secs(300));
}

#[test]
fn test_conditional_request_matchers() {
    // If-None-Match 测试
    assert!(matches_if_none_match("*", "\"xyzzy\""));
    assert!(matches_if_none_match("\"xyzzy\"", "\"xyzzy\""));
    assert!(matches_if_none_match("W/\"xyzzy\"", "\"xyzzy\""));
    assert!(matches_if_none_match("\"xyzzy\"", "W/\"xyzzy\""));
    assert!(matches_if_none_match(
        "\"foo\", \"bar\", W/\"xyzzy\"",
        "\"xyzzy\""
    ));
    assert!(!matches_if_none_match("\"foo\", \"bar\"", "\"xyzzy\""));

    // If-Modified-Since 测试（覆盖 IMF-fixdate / RFC 850 / asctime 三种 HTTP-Date 格式）
    let date_past = "Sun, 06 Nov 1994 08:49:37 GMT";
    let date_future = "Sun, 06 Nov 1994 09:49:37 GMT";
    let date_rfc850_past = "Sunday, 06-Nov-94 08:49:37 GMT";
    let date_asctime_past = "Sun Nov  6 08:49:37 1994";
    // 缓存修改时间早于或等于 IMS -> 未修改 (返回 304)
    assert!(is_not_modified_since(date_future, date_past));
    assert!(is_not_modified_since(date_past, date_past));
    assert!(is_not_modified_since(date_future, date_rfc850_past));
    assert!(is_not_modified_since(date_past, date_rfc850_past));
    assert!(is_not_modified_since(date_future, date_asctime_past));
    assert!(is_not_modified_since(date_past, date_asctime_past));
    // 缓存修改时间晚于 IMS -> 已修改
    assert!(!is_not_modified_since(date_past, date_future));
    assert!(!is_not_modified_since(date_rfc850_past, date_future));
    assert!(!is_not_modified_since(date_asctime_past, date_future));
}

#[test]
fn test_should_bypass_cache() {
    assert!(should_bypass_cache("no-cache"));
    assert!(should_bypass_cache("no-store"));
    assert!(should_bypass_cache("max-age=0"));
    assert!(should_bypass_cache("public, max-age=0, must-revalidate"));
    // 不应误伤 max-age=0123 / max-age=60 / public
    assert!(!should_bypass_cache("max-age=0123"));
    assert!(!should_bypass_cache("public, max-age=60"));
    assert!(!should_bypass_cache("public"));
}

#[tokio::test]
async fn test_vary_header_fail_closed_and_multi_headers() {
    let config = ResponseCacheConfig {
        default_ttl_secs: 60,
        max_entries: 100,
        max_memory_bytes: 1024 * 1024,
        max_body_size: 1024,
        cacheable_status: vec![200],
        cacheable_methods: vec!["GET".to_string()],
        vary_query: true,
        vary_headers: vec!["X-User".to_string()],
    };
    let plugin = ResponseCachePlugin::new(config).unwrap();

    // 1. 未配置的 Vary 维度 (如 Vary: Accept-Language) 触发 Fail-Closed 拒绝缓存
    let mut ctx_state = PluginState::with_active_slot(0);
    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    ctx.set_state(plugin.pending_state("k1".into(), false));

    let mut resp_uncovered = ResponseHeader::build(200, None).unwrap();
    resp_uncovered
        .insert_header("Vary", "Accept-Language")
        .unwrap();

    assert!(
        headers::disallowed_vary(&resp_uncovered.headers, &plugin.runtime.vary_headers).is_some(),
        "未配置的 Vary 维度必须拒绝缓存"
    );
    assert!(
        ctx.get_state::<PendingCacheState>()
            .unwrap()
            .response
            .is_none(),
        "MISS 阶段尚未确认可缓存前不应提前分配响应体收集器"
    );

    // 2. 已覆盖的 Vary 维度 (Vary: x-user) 与空值 (Vary: ) 允许缓存
    let mut ctx2_state = PluginState::with_active_slot(0);
    let mut ctx2 = PluginCtx::new(RequestCoreView::default(), &mut ctx2_state);
    ctx2.set_state(plugin.pending_state("k2".into(), false));

    let mut resp_covered = ResponseHeader::build(200, None).unwrap();
    resp_covered.insert_header("Vary", "X-User, ").unwrap();

    assert!(
        headers::disallowed_vary(&resp_covered.headers, &plugin.runtime.vary_headers).is_none(),
        "已覆盖的 Vary 维度必须允许缓存"
    );
    plugin.activate_pending_response(&mut ctx2, &resp_covered, 200, Duration::from_secs(60));
    assert!(
        ctx2.get_state::<PendingCacheState>()
            .unwrap()
            .response
            .is_some(),
        "确认可缓存后应按需激活响应体收集状态"
    );
}

#[test]
fn test_auth_cache_isolation_without_vary() {
    // 未在 vary_headers 中配置凭据维度时，带 Authorization 凭据的请求在写侧必须跳过缓存
    let config = ResponseCacheConfig {
        default_ttl_secs: 60,
        max_entries: 10000,
        max_memory_bytes: 1024 * 1024,
        max_body_size: 1024,
        cacheable_status: vec![200],
        cacheable_methods: vec!["GET".to_string()],
        vary_query: true,
        vary_headers: vec![],
    };
    let plugin = ResponseCachePlugin::new(config).unwrap();

    let mut ctx_state = PluginState::with_active_slot(0);

    let mut ctx = PluginCtx::new(RequestCoreView::default(), &mut ctx_state);
    ctx.set_state(plugin.pending_state("auth_key".into(), true));

    assert!(
        !auth_policy::authenticated_response_is_cacheable(&ctx, None),
        "带凭据请求在无 public/s-maxage 响应指令时不得写入共享缓存"
    );
    assert!(
        ctx.get_state::<PendingCacheState>()
            .unwrap()
            .response
            .is_none(),
        "拒绝缓存后不应构造响应体收集状态"
    );
}

#[test]
fn test_request_multiple_cache_control_headers_bypass_cache() {
    let plugin = ResponseCachePlugin::new(ResponseCacheConfig::default()).unwrap();
    let mut req = pingora::http::RequestHeader::build("GET", b"/api/items", None).unwrap();
    req.append_header("Cache-Control", "max-age=60").unwrap();
    req.append_header("Cache-Control", "no-cache").unwrap();
    assert!(
        !plugin.request_is_cacheable(&req),
        "多行请求 Cache-Control 只要任一行包含 no-cache 就必须旁路缓存"
    );
}

#[test]
fn test_fork_keeps_old_generation_unchanged_and_bound_change_requires_new_instance() {
    let plugin = ResponseCachePlugin::new(ResponseCacheConfig {
        default_ttl_secs: 300,
        ..Default::default()
    })
    .expect("构造响应缓存插件");
    let namespace_before = plugin.runtime.config_prefix.clone();
    assert!(
        plugin
            .fork_with_config(Some(&serde_json::json!({ "default_ttl_secs": 600 })))
            .expect("TTL 配置派生")
            .is_some(),
        "仅运行参数变化时应派生共享缓存的新实例"
    );
    assert_eq!(plugin.runtime.default_ttl_secs, 300);
    assert_eq!(
        plugin.runtime.config_prefix, namespace_before,
        "派生新代际不得修改旧实例命名空间"
    );

    assert!(
        plugin
            .fork_with_config(Some(&serde_json::json!({ "max_entries": 1 })))
            .expect("边界变化应返回需重建而非错误")
            .is_none(),
        "缓存容量边界变化必须创建独立实例"
    );
}

#[test]
fn test_custom_bounds_not_overwritten_by_shared_pool_and_fork_keeps_budget() {
    use crate::runtime::{BodyMemoryBudget, PluginBuildContext};

    let custom_budget = BodyMemoryBudget::new(2048);
    let pool = ResponseCachePool::new(1024, 4);
    let ctx = PluginBuildContext::new(None)
        .with_body_budget(custom_budget.clone())
        .with_response_cache(Arc::new(pool.clone()));
    let custom_plugin = ResponseCachePlugin::with_context(
        ResponseCacheConfig {
            max_entries: 16,
            max_memory_bytes: 65_536,
            ..Default::default()
        },
        &ctx,
    )
    .unwrap();

    let custom_key = ResponseCacheKey::from("k-custom".to_string());
    custom_plugin.cache.insert(
        custom_key.clone(),
        Arc::new(CacheEntry {
            status: 200,
            headers: Arc::from(Vec::new()),
            body: Bytes::from_static(b"v"),
            etag: None,
            last_modified: None,
            created_at: Instant::now(),
            ttl: Duration::from_secs(60),
        }),
    );
    assert!(
        pool.cache().get(&custom_key).is_none(),
        "显式自定义容量配置的缓存不得被网关共享池覆盖"
    );

    let forked = custom_plugin
        .fork_with_config(Some(&serde_json::json!({
            "default_ttl_secs": 120,
            "max_entries": 16,
            "max_memory_bytes": 65536
        })))
        .unwrap()
        .expect("同容量参数派生应返回新实例");
    let state = forked.as_ref().name();
    assert_eq!(state, "ResponseCache");
    // 验证 body_budget 通过 fork_with_config 保留
    assert!(custom_plugin.body_budget.try_reserve(2048).is_some());
    assert_eq!(custom_budget.used_bytes(), 0);
    let _hold = custom_plugin.body_budget.try_reserve(2048).unwrap();
    // 同一共享预算句柄上继续申请应失败
    assert!(custom_plugin.body_budget.clone().try_reserve(1).is_none());
}

#[test]
fn test_auth_cache_policy_blocks_mismatched_and_custom_auth_credentials() {
    use super::auth_policy::{AuthCachePolicy, evaluate_auth_cache_policy};
    use pingora::http::RequestHeader;

    let only_auth_vary = ResponseCachePlugin::new(ResponseCacheConfig {
        vary_headers: vec!["Authorization".to_string()],
        ..Default::default()
    })
    .unwrap();
    let both_vary = ResponseCachePlugin::new(ResponseCacheConfig {
        vary_headers: vec!["Authorization".to_string(), "Cookie".to_string()],
        ..Default::default()
    })
    .unwrap();

    // 1. 携带 Cookie 但 vary_headers 仅含 Authorization -> 必须 NeverCache
    let mut cookie_req = RequestHeader::build("GET", b"/api/profile", None).unwrap();
    cookie_req.insert_header("Cookie", "sid=user-a").unwrap();
    let mut ctx_plain_state = PluginState::default();
    let ctx_plain = PluginCtx::new(RequestCoreView::default(), &mut ctx_plain_state);
    assert_eq!(
        evaluate_auth_cache_policy(&cookie_req, &ctx_plain, &only_auth_vary.runtime),
        AuthCachePolicy::NeverCache,
        "带 Cookie 请求在 vary_headers 仅含 Authorization 时必须禁止缓存"
    );

    // 2. 同时携带 Authorization 和 Cookie，且 vary_headers 仅含 Authorization -> 必须 NeverCache
    let mut dual_req = RequestHeader::build("GET", b"/api/profile", None).unwrap();
    dual_req.insert_header("Authorization", "Bearer a").unwrap();
    dual_req.insert_header("Cookie", "sid=user-a").unwrap();
    assert_eq!(
        evaluate_auth_cache_policy(&dual_req, &ctx_plain, &only_auth_vary.runtime),
        AuthCachePolicy::NeverCache
    );
    assert_eq!(
        evaluate_auth_cache_policy(&dual_req, &ctx_plain, &both_vary.runtime),
        AuthCachePolicy::VaryAuthenticated
    );

    // 3. 携带非标准认证凭据（如 ApiKey / ApiSignature）即使有 Authorization in vary 也必须 NeverCache
    let mut custom_ctx_state = PluginState::default();
    let mut custom_ctx = PluginCtx::new(RequestCoreView::default(), &mut custom_ctx_state);
    crate::impls::mark_custom_auth_credentials(&mut custom_ctx);
    let mut auth_req = RequestHeader::build("GET", b"/api/profile", None).unwrap();
    auth_req.insert_header("Authorization", "Bearer a").unwrap();
    assert_eq!(
        evaluate_auth_cache_policy(&auth_req, &custom_ctx, &only_auth_vary.runtime),
        AuthCachePolicy::NeverCache,
        "非标准/已剥离认证凭据必须 Fail-Closed 禁止共享缓存"
    );
}

#[test]
fn test_expired_entry_evicts_lazily_and_strict_shared_auth_directives() {
    let cache = config::build_bounded_cache(1024 * 1024, 16);
    let now = Instant::now();
    let expired = Arc::new(CacheEntry {
        status: 200,
        headers: Arc::from([]),
        body: Bytes::new(),
        etag: None,
        last_modified: None,
        created_at: now - Duration::from_secs(10),
        ttl: Duration::from_secs(1),
    });
    let live = Arc::new(CacheEntry {
        status: 200,
        headers: Arc::from([]),
        body: Bytes::new(),
        etag: None,
        last_modified: None,
        created_at: now,
        ttl: Duration::from_secs(60),
    });
    cache.insert("expired".into(), expired);
    cache.insert("live".into(), live);
    assert!(
        cache
            .get(&ResponseCacheKey::from("expired"))
            .is_some_and(|e| e.is_expired(now))
    );
    assert!(
        cache
            .get(&ResponseCacheKey::from("live"))
            .is_some_and(|e| !e.is_expired(now))
    );

    assert!(!auth_policy::cache_control_allows_shared_auth(Some(
        "s-maxage=0"
    )));
    assert!(!auth_policy::cache_control_allows_shared_auth(Some(
        "public-hint"
    )));
    assert!(auth_policy::cache_control_allows_shared_auth(Some(
        "s-maxage=10"
    )));
    assert!(auth_policy::cache_control_allows_shared_auth(Some(
        "private, must-revalidate"
    )));
}
