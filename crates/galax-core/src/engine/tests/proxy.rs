use super::*;
use crate::ProxyCtx;
use pingora::proxy::Session;
use tokio::io::AsyncWriteExt;
#[tokio::test]
async fn test_active_conns_saturating_and_reselect_cleanup() {
    use galax_discovery::ServiceInstance;
    use galax_lb::LbNode;
    use std::sync::Arc;

    let node1 = Arc::new(LbNode::new(Arc::new(ServiceInstance {
        service_name: "svc".to_string(),
        instance_id: "inst1".to_string(),
        ip: "127.0.0.1".to_string(),
        port: 8080,
        weight: 1,
        metadata: HashMap::new(),
        sni_host: None,
    })));

    let node2 = Arc::new(LbNode::new(Arc::new(ServiceInstance {
        service_name: "svc".to_string(),
        instance_id: "inst2".to_string(),
        ip: "127.0.0.2".to_string(),
        port: 8080,
        weight: 1,
        metadata: HashMap::new(),
        sni_host: None,
    })));

    let mut ctx = crate::ProxyCtx::default();

    // 1. 模拟 select_lb_peer 挑选 node1
    ctx.bind_target_node(node1.clone(), true);
    assert_eq!(node1.active_conns(), 1);

    // 2. 模拟重试重新挑选 node2，验证旧节点 node1 计数自动归还
    ctx.bind_target_node(node2.clone(), true);

    assert_eq!(node1.active_conns(), 0, "旧实例计数应被正确归还");
    assert_eq!(node2.active_conns(), 1, "新实例计数应增加");

    // 3. 模拟正常 handle_logging 释放守卫
    ctx.release_target_instance();
    assert_eq!(node2.active_conns(), 0);

    // 4. 模拟二次释放（幂等）及 Drop 自动清理，验证不重复扣减且不下溢
    ctx.release_target_instance();
    assert_eq!(node2.active_conns(), 0, "重复释放应幂等归零，避免下溢");

    // 5. 模拟未调用 release_target_instance 直接 Drop 上下文时的自动归还
    {
        let mut scoped_ctx = crate::ProxyCtx::default();
        scoped_ctx.bind_target_node(node2.clone(), true);
        assert_eq!(node2.active_conns(), 1);
    }
    assert_eq!(
        node2.active_conns(),
        0,
        "ProxyCtx Drop 时应自动归还在途连接计数"
    );
}

#[test]
fn test_h2_authority_matches_case_insensitive_host_predicate() {
    let routes = vec![RouteDefinition {
        id: "host-test-route".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/api/**".to_string()]),
            host: Some(vec!["api.example.com".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    }];
    let registry = RouteRegistry::new(routes).unwrap();

    // 模拟 HTTP/2 请求场景:HeaderMap 中无 Host 头,通过 URI authority / host 提供
    let uri: http::Uri = "https://api.example.com/api/v1/users".parse().unwrap();
    let headers = http::HeaderMap::new();

    let matched = registry.match_route(uri.path(), "GET", uri.query(), |name| {
        if name.eq_ignore_ascii_case("Host") {
            headers
                .get(name)
                .and_then(|val| val.to_str().ok())
                .or_else(|| uri.host())
        } else {
            headers.get(name).and_then(|val| val.to_str().ok())
        }
    });

    assert!(matched.is_some(), "HTTP/2 authority 应该成功命中 host 谓词");
    assert_eq!(matched.unwrap().0.id.as_ref(), "host-test-route");
}

#[tokio::test]
async fn test_resolve_direct_peer_ipv6_bracket_syntax() {
    let base = RuntimeConfig::default();
    let gateway = Gateway::new(base, TimeoutConfig::default(), None).unwrap();

    use crate::proxy::dns::parse_direct_target;

    let engine = gateway.proxy_engine();

    // 1. 标准带端口 SocketAddr: "[::1]:8080"
    let compiled = parse_direct_target("[::1]:8080", false);
    let (addr, sni, _) = engine
        .resolve_direct_peer_compiled(&compiled, false, UpstreamProtocol::Http)
        .await
        .unwrap();
    assert_eq!(addr.ip().to_string(), "::1");
    assert_eq!(addr.port(), 8080);
    assert_eq!(sni, "");

    // 2. 带方括号无端口: "[::1]" -> 默认端口 80 (TLS 为 443)
    let compiled = parse_direct_target("[::1]", false);
    let (addr, sni, _) = engine
        .resolve_direct_peer_compiled(&compiled, false, UpstreamProtocol::Http)
        .await
        .unwrap();
    assert_eq!(addr.ip().to_string(), "::1");
    assert_eq!(addr.port(), 80);
    assert_eq!(sni, "");

    let compiled = parse_direct_target("[::1]", true);
    let (addr, sni, _) = engine
        .resolve_direct_peer_compiled(&compiled, true, UpstreamProtocol::Http)
        .await
        .unwrap();
    assert_eq!(addr.ip().to_string(), "::1");
    assert_eq!(addr.port(), 443);
    assert_eq!(sni, "::1");

    // 3. 裸 IPv6 字面量拒绝
    let compiled = parse_direct_target("::1", false);
    let err = engine
        .resolve_direct_peer_compiled(&compiled, false, UpstreamProtocol::Http)
        .await;
    assert!(err.is_err());
}

#[tokio::test]
async fn test_encoded_path_traversal_is_rejected_without_waf_plugin() {
    let mut config = RuntimeConfig::default();
    config.routes.push(RouteDefinition {
        id: "api".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/api/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    });
    let gateway = Gateway::new(config, TimeoutConfig::default(), None).unwrap();
    gateway.mark_ready();
    let engine = gateway.proxy_engine();

    let (mut client, server) = tokio::io::duplex(4096);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    client
        .write_all(
            b"GET /api/%2e%2e/admin HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("写入测试请求失败");
    session.read_request().await.expect("读取测试请求失败");

    let mut ctx = ProxyCtx::default();
    let short_circuited = engine
        .handle_request_filter(&mut session, &mut ctx)
        .await
        .expect("请求过滤不应返回内部错误");

    assert!(short_circuited, "编码路径穿越必须在前置路由阶段短路");
    assert_eq!(ctx.lifecycle.short_circuit_status(), Some(400));
}

#[tokio::test]
async fn test_literal_backslash_path_is_rejected() {
    use tokio::io::AsyncWriteExt;

    let mut config = RuntimeConfig::default();
    config.routes.push(RouteDefinition {
        id: "api".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/api/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    });
    let gateway = Gateway::new(config, TimeoutConfig::default(), None).unwrap();
    gateway.mark_ready();
    let engine = gateway.proxy_engine();

    let (mut client, server) = tokio::io::duplex(4096);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    client
        .write_all(
            b"GET /api\\..\\admin HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n",
        )
        .await
        .expect("写入测试请求失败");
    session
        .read_request()
        .await
        .expect("Pingora 应接受字面反斜杠路径并由网关安全校验拒绝");
    let mut ctx = crate::ProxyCtx::default();
    let handled = engine
        .handle_request_filter(&mut session, &mut ctx)
        .await
        .expect("字面反斜杠路径应被安全短路");
    assert!(handled);
    assert_eq!(ctx.lifecycle.short_circuit_status(), Some(400));
}

#[test]
fn test_cleanup_orphan_plugins_exact_set_difference() {
    let global_plugin = PluginDefinition {
        name: "Header".to_string(),
        order: 1,
        args: Some(serde_json::json!({
            "rules": [{ "action": "add", "target": "request", "name": "X-G", "value": "1" }]
        })),
    };
    let route = RouteDefinition {
        id: "r1".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/r1/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![PluginDefinition {
            name: "Header".to_string(),
            order: 2,
            args: Some(serde_json::json!({
                "rules": [{ "action": "add", "target": "request", "name": "X-R", "value": "2" }]
            })),
        }],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    };
    let base = RuntimeConfig {
        routes: vec![route],
        global_plugins: vec![global_plugin.clone()],
        ..Default::default()
    };
    let instance_cache = PluginInstanceCache::default();
    let mut staged = PluginCacheStaged::default();
    let empty_static_sites = HashMap::new();
    let mut build_ctx = RouteBuildContext {
        instance_cache: &instance_cache,
        staged_plugins: &mut staged,
        policy_slots: None,
        static_sites: &empty_static_sites,
        grpc_transcode: None,
    };
    let registry = build_compiled_route_registry(&base, &mut build_ctx, None, false)
        .unwrap()
        .registry;
    assert_eq!(registry.route_count(), 1);
    assert_eq!(
        instance_cache.len(),
        0,
        "未调用 commit_staged 前共享缓存不得被锁外编译污染"
    );
    instance_cache.commit_staged(staged);
    assert_eq!(instance_cache.len(), 2);

    // 收集活跃键
    let active_keys = collect_active_plugin_keys_from_config(&base);
    assert_eq!(active_keys.len(), 2);

    // 差集 GC 清理不应误删活跃键
    instance_cache.cleanup_orphans(&active_keys);
    assert_eq!(instance_cache.len(), 2);

    // 如果新的活跃键集合为空，执行 GC 后应该回收孤儿
    let empty_keys = HashSet::new();
    instance_cache.cleanup_orphans(&empty_keys);
    assert_eq!(instance_cache.len(), 0);
}

#[test]
fn test_plugin_cache_forks_config_generation_without_mutating_old_instance() {
    let cache = PluginInstanceCache::default();
    let original = PluginDefinition {
        name: "RateLimit".to_string(),
        order: 0,
        args: Some(serde_json::json!({
            "algorithm": { "type": "TokenBucket", "capacity": 10, "refill_rate": 1 }
        })),
    };
    let updated = PluginDefinition {
        name: "RateLimit".to_string(),
        order: 0,
        args: Some(serde_json::json!({
            "algorithm": { "type": "TokenBucket", "capacity": 20, "refill_rate": 2 }
        })),
    };

    let mut staged = PluginCacheStaged::default();
    let old_plugin = cache
        .resolve_staged(&mut staged, "route-a", 0, &original)
        .unwrap();
    let reused_in_stage = cache
        .resolve_staged(&mut staged, "route-a", 0, &original)
        .unwrap();
    assert!(
        Arc::ptr_eq(&old_plugin, &reused_in_stage),
        "同轮暂存内同配置必须复用同一实例"
    );
    cache.commit_staged(staged);

    let mut staged_reuse = PluginCacheStaged::default();
    let reused = cache
        .resolve_staged(&mut staged_reuse, "route-a", 0, &original)
        .unwrap();
    assert!(
        Arc::ptr_eq(&old_plugin, &reused),
        "已提交同配置必须复用同一实例"
    );
    assert!(staged_reuse.is_empty(), "命中已提交缓存不应产生多余暂存项");

    let mut staged_updated = PluginCacheStaged::default();
    let new_plugin = cache
        .resolve_staged(&mut staged_updated, "route-a", 0, &updated)
        .unwrap();
    assert!(
        !Arc::ptr_eq(&old_plugin, &new_plugin),
        "配置变化必须派生新实例，旧代际继续持有旧实例"
    );
    // 未提交前，共享缓存仍保持旧配置
    let mut staged_check_old = PluginCacheStaged::default();
    let still_old = cache
        .resolve_staged(&mut staged_check_old, "route-a", 0, &original)
        .unwrap();
    assert!(
        Arc::ptr_eq(&old_plugin, &still_old),
        "新配置未提交前，共享缓存不得被覆盖"
    );

    cache.commit_staged(staged_updated);
    let mut staged_after = PluginCacheStaged::default();
    let updated_again = cache
        .resolve_staged(&mut staged_after, "route-a", 0, &updated)
        .unwrap();
    assert!(
        Arc::ptr_eq(&new_plugin, &updated_again),
        "新配置提交后必须复用新代际实例"
    );
}

#[test]
fn test_plugin_instance_cache_isolated_between_gateways() {
    let mut cfg1 = RuntimeConfig::default();
    cfg1.global_plugins.push(PluginDefinition {
        name: "Header".to_string(),
        order: 1,
        args: Some(serde_json::json!({
            "rules": [{ "action": "add", "target": "request", "name": "X-G1", "value": "1" }]
        })),
    });
    let gw1 = Gateway::new(cfg1, TimeoutConfig::default(), None).unwrap();
    let gw2 = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None).unwrap();

    assert_eq!(
        gw1.engine
            .state
            .load()
            .runtime()
            .plugin_instance_cache
            .len(),
        1
    );
    assert_eq!(
        gw2.engine
            .state
            .load()
            .runtime()
            .plugin_instance_cache
            .len(),
        0
    );

    // gw2 清理空活跃集不得影响 gw1 的活跃插件实例
    gw2.engine
        .state
        .load()
        .runtime()
        .plugin_instance_cache
        .cleanup_orphans(&HashSet::new());
    assert_eq!(
        gw1.engine
            .state
            .load()
            .runtime()
            .plugin_instance_cache
            .len(),
        1,
        "gw2 的 GC 不得误删 gw1 的插件实例"
    );
}

#[tokio::test]
async fn test_duplicate_host_header_is_rejected_before_route_match() {
    use tokio::io::AsyncWriteExt;

    let mut config = RuntimeConfig::default();
    config.routes.push(RouteDefinition {
        id: "host-route".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            host: Some(vec!["a.example.com".to_string()]),
            path: Some(vec!["/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    });
    let gateway = Gateway::new(config, TimeoutConfig::default(), None).unwrap();
    gateway.mark_ready();
    let engine = gateway.proxy_engine();

    let (mut client, server) = tokio::io::duplex(4096);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: a.example.com\r\nConnection: close\r\n\r\n")
        .await
        .expect("写入测试请求失败");
    session.read_request().await.expect("读取测试请求失败");
    session
        .req_header_mut()
        .append_header(
            http::header::HOST,
            http::HeaderValue::from_static("b.example.com"),
        )
        .expect("追加重复 Host 头应成功");

    let mut ctx = crate::ProxyCtx::default();
    let handled = engine
        .handle_request_filter(&mut session, &mut ctx)
        .await
        .expect("重复 Host 请求应被安全短路");
    assert!(handled, "重复 Host 必须在前置阶段短路拒绝");
    assert_eq!(ctx.lifecycle.short_circuit_status(), Some(400));
}
