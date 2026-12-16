use super::*;
#[tokio::test]
async fn test_direct_dns_failure_populates_negative_cache() {
    let lb_registry = Arc::new(LoadBalancerRegistry::default());
    let gateway = Gateway::new(
        lb_registry,
        RuntimeConfig::default(),
        TimeoutConfig::default(),
        None,
    )
    .expect("创建 Gateway 实例失败");

    // 触发必然失败的域名解析（.invalid 为 RFC 6761 保留无效顶级域）
    let err = gateway
        .proxy_engine()
        .resolve_direct_peer(
            "nonexistent-galax-negative-cache-test.invalid:8080",
            false,
            UpstreamProtocol::Http,
        )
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
        .dns_cache
        .get(&cache_key)
        .expect("DNS 解析失败后应立即写入负缓存条目");
    assert!(entry.addrs.is_empty(), "负缓存条目地址列表应为空");
    assert!(
        entry.expires_at > std::time::Instant::now(),
        "负缓存条目应处于未过期状态"
    );
}

#[test]
fn test_fail_to_connect_retries_and_tracks_failed_instances() {
    use galax_discovery::ServiceInstance;
    use pingora::upstreams::peer::HttpPeer;

    let lb_registry = Arc::new(LoadBalancerRegistry::default());
    let gw = Gateway::new(
        lb_registry,
        RuntimeConfig::default(),
        TimeoutConfig::default(),
        None,
    )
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
    ctx.bind_target_instance(node1.instance.clone(), Some(node1.acquire_in_flight()));
    assert_eq!(node1.active_conns(), 1);
    let err1 = gw.proxy_engine().handle_fail_to_connect(
        &peer1,
        &mut ctx,
        pingora::Error::new(pingora::ErrorType::ConnectRefused),
    );
    assert!(err1.retry());
    assert_eq!(ctx.upstream_retry_count, 1);
    assert_eq!(ctx.failed_instances(), &["inst-1".to_string()]);
    assert_eq!(node1.active_conns(), 0);

    // 第 2 次建连失败：仍允许重试
    ctx.bind_target_instance(node2.instance.clone(), Some(node2.acquire_in_flight()));
    let err2 = gw.proxy_engine().handle_fail_to_connect(
        &peer2,
        &mut ctx,
        pingora::Error::new(pingora::ErrorType::ConnectRefused),
    );
    assert!(err2.retry());
    assert_eq!(ctx.upstream_retry_count, 2);
    assert_eq!(
        ctx.failed_instances(),
        &["inst-1".to_string(), "inst-2".to_string()]
    );
    assert_eq!(node2.active_conns(), 0);

    // 第 3 次建连失败：超过 MAX_CONNECT_RETRIES=2，不再重试
    ctx.bind_target_instance(node3.instance.clone(), Some(node3.acquire_in_flight()));
    let err3 = gw.proxy_engine().handle_fail_to_connect(
        &peer3,
        &mut ctx,
        pingora::Error::new(pingora::ErrorType::ConnectRefused),
    );
    assert!(!err3.retry());
    assert_eq!(ctx.upstream_retry_count, 2);
}

#[test]
fn test_gateway_instance_resources_and_generation_runtime_are_isolated() {
    let first = Gateway::new(
        Arc::new(LoadBalancerRegistry::default()),
        RuntimeConfig::default(),
        TimeoutConfig::default(),
        None,
    )
    .expect("创建首个网关");
    let second = Gateway::new(
        Arc::new(LoadBalancerRegistry::default()),
        RuntimeConfig::default(),
        TimeoutConfig::default(),
        None,
    )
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
    let gateway = Gateway::new(
        Arc::new(LoadBalancerRegistry::default()),
        RuntimeConfig::default(),
        TimeoutConfig::default(),
        None,
    )
    .expect("创建网关");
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
