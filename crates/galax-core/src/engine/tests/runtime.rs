use std::time::Duration;

use super::*;
#[tokio::test]
async fn test_direct_dns_failure_populates_negative_cache() {
    let gateway = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
        .expect("创建 Gateway 实例失败");

    // 触发必然失败的域名解析（.invalid 为 RFC 6761 保留无效顶级域）
    let compiled = crate::proxy::dns::parse_direct_target(
        "nonexistent-galax-negative-cache-test.invalid:8080",
        false,
    );
    let err = gateway
        .proxy_engine()
        .resolve_direct_peer_compiled(&compiled, false, UpstreamProtocol::Http)
        .await
        .expect_err("无效域名解析应返回错误");
    assert!(
        err.to_string().contains("DNSResolve"),
        "应返回 DNS 解析相关错误，实际: {err}"
    );

    // 验证负缓存条目已写入且在有效期内（addrs 为空）
    let cache_key: Arc<str> = Arc::from("nonexistent-galax-negative-cache-test.invalid:8080");
    let entry = gateway
        .engine
        .dns
        .get_cached(&cache_key)
        .expect("DNS 解析失败后应立即写入负缓存条目");
    assert!(entry.addrs.is_empty(), "负缓存条目地址列表应为空");
    assert!(
        entry.expires_at > std::time::Instant::now(),
        "负缓存条目应处于未过期状态"
    );
}

#[tokio::test]
async fn test_fail_to_connect_retries_and_tracks_failed_instances() {
    use galax_discovery::ServiceInstance;
    use pingora::proxy::Session;
    use pingora::upstreams::peer::HttpPeer;
    use tokio::io::AsyncWriteExt;

    let (mut client, server) = tokio::io::duplex(1024);
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut session = Session::new_h1(Box::new(server));
    session.read_request().await.unwrap();

    let gw = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
        .expect("创建 Gateway 失败");

    let node1 = Arc::new(galax_lb::LbNode::new(Arc::new(ServiceInstance {
        service_name: "svc".to_string(),
        instance_id: "inst-1".to_string(),
        ip: "127.0.0.1".to_string(),
        port: 18081,
        weight: 100,
        metadata: HashMap::new(),
        sni_host: None,
    })));
    let node2 = Arc::new(galax_lb::LbNode::new(Arc::new(ServiceInstance {
        service_name: "svc".to_string(),
        instance_id: "inst-2".to_string(),
        ip: "127.0.0.1".to_string(),
        port: 18082,
        weight: 100,
        metadata: HashMap::new(),
        sni_host: None,
    })));
    let node3 = Arc::new(galax_lb::LbNode::new(Arc::new(ServiceInstance {
        service_name: "svc".to_string(),
        instance_id: "inst-3".to_string(),
        ip: "127.0.0.1".to_string(),
        port: 18083,
        weight: 100,
        metadata: HashMap::new(),
        sni_host: None,
    })));

    let mut ctx = crate::ProxyCtx::default();
    let peer1 = HttpPeer::new(("127.0.0.1", 18081), false, String::new());
    let peer2 = HttpPeer::new(("127.0.0.1", 18082), false, String::new());
    let peer3 = HttpPeer::new(("127.0.0.1", 18083), false, String::new());

    // 第 1 次建连失败：应标记重试并归还 node1 连接计数
    ctx.bind_target_node(node1.clone(), true);
    assert_eq!(node1.active_conns(), 1);
    let err1 = gw.proxy_engine().handle_fail_to_connect(
        &mut session,
        &peer1,
        &mut ctx,
        pingora::Error::new(pingora::ErrorType::ConnectRefused),
    );
    assert!(err1.retry());
    assert_eq!(ctx.upstream_retry_count(), 1);
    assert_eq!(ctx.failed_instances(), &["inst-1".to_string()]);
    assert_eq!(node1.active_conns(), 0);

    // 第 2 次建连失败：仍允许重试
    ctx.bind_target_node(node2.clone(), true);
    let err2 = gw.proxy_engine().handle_fail_to_connect(
        &mut session,
        &peer2,
        &mut ctx,
        pingora::Error::new(pingora::ErrorType::ConnectRefused),
    );
    assert!(err2.retry());
    assert_eq!(ctx.upstream_retry_count(), 2);
    assert_eq!(
        ctx.failed_instances(),
        &["inst-1".to_string(), "inst-2".to_string()]
    );
    assert_eq!(node2.active_conns(), 0);

    // 第 3 次建连失败：超过默认 max_retries=2，不再重试
    ctx.bind_target_node(node3.clone(), true);
    let err3 = gw.proxy_engine().handle_fail_to_connect(
        &mut session,
        &peer3,
        &mut ctx,
        pingora::Error::new(pingora::ErrorType::ConnectRefused),
    );
    assert!(!err3.retry());
    assert_eq!(ctx.upstream_retry_count(), 2);
}

#[test]
fn test_gateway_instance_resources_and_generation_runtime_are_isolated() {
    let first = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
        .expect("创建首个网关");
    let second = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
        .expect("创建第二个网关");

    let first_state = first.engine.state.load_full();
    let second_state = second.engine.state.load_full();
    assert_eq!(first_state.generation_id(), 1);
    assert_eq!(second_state.generation_id(), 1);
    assert!(!Arc::ptr_eq(
        &first_state.runtime().lb_registry,
        &second_state.runtime().lb_registry
    ));
    assert!(!Arc::ptr_eq(
        &first_state.runtime().session_registry,
        &second_state.runtime().session_registry
    ));
    assert!(!Arc::ptr_eq(
        &first.engine.resources.metrics,
        &second.engine.resources.metrics
    ));

    let first_reservation = first
        .engine
        .resources
        .body_budget
        .try_reserve(1024)
        .expect("首个网关预算应足够");
    assert_eq!(first.engine.resources.body_budget.used_bytes(), 1024);
    assert_eq!(second.engine.resources.body_budget.used_bytes(), 0);
    drop(first_reservation);
}

#[test]
fn test_generation_derive_inherits_unchanged_dimensions_and_bumps_id_once() {
    let gateway =
        Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None).expect("创建网关");
    let base = gateway.engine.state.load_full();

    let next_revision = base.derive(GenerationPatch::new().with_applied_local_revision(7));
    assert_eq!(
        next_revision.generation_id(),
        base.generation_id().saturating_add(1),
        "代际派生必须且只能递增一次代际编号"
    );
    assert_eq!(next_revision.applied_local_revision(), 7);
    assert!(Arc::ptr_eq(
        base.route_registry(),
        next_revision.route_registry()
    ));
    assert!(Arc::ptr_eq(
        base.dynamic_routes(),
        next_revision.dynamic_routes()
    ));
    assert!(Arc::ptr_eq(base.mcp(), next_revision.mcp()));
    assert!(Arc::ptr_eq(
        base.tls_cert_manager(),
        next_revision.tls_cert_manager()
    ));
    assert!(Arc::ptr_eq(
        base.control_meta(),
        next_revision.control_meta()
    ));
    assert!(
        std::ptr::eq(base.runtime(), next_revision.runtime()),
        "未声明补丁维度必须共享旧代际运行组件"
    );

    let replacement_mcp = Arc::new(galax_mcp::McpGatewaySnapshot::default());
    let next_mcp = base.derive(GenerationPatch::new().with_mcp(Arc::clone(&replacement_mcp)));
    assert_eq!(
        next_mcp.generation_id(),
        base.generation_id().saturating_add(1)
    );
    assert_eq!(
        next_mcp.applied_local_revision(),
        base.applied_local_revision(),
        "未设置修订号补丁时必须继承旧代际本地修订号"
    );
    assert!(Arc::ptr_eq(next_mcp.mcp(), &replacement_mcp));
    assert!(Arc::ptr_eq(
        base.route_registry(),
        next_mcp.route_registry()
    ));
    assert!(Arc::ptr_eq(base.control_meta(), next_mcp.control_meta()));
}

#[tokio::test]
async fn test_route_retry_policy_triggers_status_retry_for_idempotent_method_only() {
    use galax_model::RetryConfig;
    use pingora::http::ResponseHeader;
    use pingora::proxy::Session;
    use pingora::upstreams::peer::HttpPeer;
    use tokio::io::AsyncWriteExt;

    let mut config = RuntimeConfig::default();
    let mut route = RouteDefinition::new("r-retry", "http://127.0.0.1:8080");
    route.retry = Some(RetryConfig {
        enabled: Some(true),
        max_retries: Some(2),
        methods: None,
        on_connect: Some(true),
        on_timeout: Some(true),
        on_status: Some(vec![503]),
        on_grpc_status: None,
        backoff_ms: Some(20),
        max_backoff_ms: Some(100),
        total_budget_ms: Some(2000),
    });
    config.routes.push(route);

    let gw = Gateway::new(config, TimeoutConfig::default(), None).expect("创建 Gateway 失败");
    let engine = gw.proxy_engine();
    let state = gw.engine.state.load_full();
    let entry = state
        .route_registry()
        .get_entry("r-retry")
        .expect("路由应存在");
    let peer = HttpPeer::new(("127.0.0.1", 8080), false, String::new());

    // GET 命中 503 应触发状态码重试并记录 20ms 退避
    let (mut client, server) = tokio::io::duplex(1024);
    client
        .write_all(b"GET /items HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut session = Session::new_h1(Box::new(server));
    session.read_request().await.unwrap();
    let mut ctx = crate::ProxyCtx::default();
    ctx.set_generation(Arc::clone(&state));
    ctx.matched_entry = Some(Arc::clone(entry));
    let mut resp = ResponseHeader::build(503, None).unwrap();
    let err = engine
        .handle_upstream_response_filter(&mut session, &mut resp, &mut ctx)
        .expect_err("幂等 GET 命中 503 应触发状态码重试错误");
    let err = engine.handle_error_while_proxy(&peer, &mut session, err, &mut ctx, false);
    assert!(err.retry(), "GET 503 应被标记为允许重试");
    assert_eq!(ctx.upstream_retry_count(), 1);
    assert_eq!(
        ctx.retry_mut_if_init().and_then(|r| r.take_backoff()),
        Some(Duration::from_millis(20))
    );

    // POST 非幂等方法命中 503 不得重试
    let (mut client_post, server_post) = tokio::io::duplex(1024);
    client_post
        .write_all(b"POST /items HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut session_post = Session::new_h1(Box::new(server_post));
    session_post.read_request().await.unwrap();
    let mut ctx_post = crate::ProxyCtx::default();
    ctx_post.set_generation(Arc::clone(&state));
    ctx_post.matched_entry = Some(Arc::clone(entry));
    let mut resp_post = ResponseHeader::build(503, None).unwrap();
    assert!(
        engine
            .handle_upstream_response_filter(&mut session_post, &mut resp_post, &mut ctx_post)
            .is_ok(),
        "非幂等 POST 不应触发状态码重试"
    );
}

#[tokio::test]
async fn test_traceparent_propagation_extracts_and_injects_upstream_header() {
    use galax_model::TracingConfig;
    use pingora::http::RequestHeader;
    use pingora::proxy::Session;
    use tokio::io::AsyncWriteExt;

    let tracing_cfg = TracingConfig {
        enabled: true,
        sample_ratio: 1.0,
        ..Default::default()
    };
    let (gw, _) = Gateway::new_with_tracing(
        RuntimeConfig::default(),
        TimeoutConfig::default(),
        None,
        &tracing_cfg,
    )
    .expect("创建启用追踪的 Gateway 失败");
    let engine = gw.proxy_engine();

    let incoming_tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    let (mut client, server) = tokio::io::duplex(1024);
    client
        .write_all(
            format!(
                "GET /trace HTTP/1.1\r\nHost: localhost\r\ntraceparent: {incoming_tp}\r\ntracestate: vendor=abc\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let mut session = Session::new_h1(Box::new(server));
    session.read_request().await.unwrap();

    let mut ctx = crate::ProxyCtx::default();
    engine
        .handle_early_request_filter(&mut session, &mut ctx)
        .expect("early_request_filter 应成功");
    let mut upstream_req = RequestHeader::build("GET", b"/trace", None).unwrap();
    engine
        .handle_upstream_request_filter(&mut session, &mut upstream_req, &mut ctx)
        .expect("upstream_request_filter 应成功");

    let forwarded_tp = upstream_req
        .headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .expect("发往上游的请求必须注入 traceparent");
    assert!(
        forwarded_tp.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"),
        "必须沿用入站 trace_id: {forwarded_tp}"
    );
    assert_ne!(forwarded_tp, incoming_tp, "网关应生成新的子 span_id");
    assert!(forwarded_tp.ends_with("-01"), "必须继承父级 sampled 标志");
    assert_eq!(
        upstream_req
            .headers
            .get("tracestate")
            .and_then(|v| v.to_str().ok()),
        Some("vendor=abc"),
        "必须透传 tracestate"
    );
}
