use super::*;

fn make_instance(id: &str, ip: &str, lane: Option<&str>) -> Arc<ServiceInstance> {
    let mut metadata = HashMap::new();
    if let Some(l) = lane {
        metadata.insert("lane".to_string(), l.to_string());
    }
    Arc::new(ServiceInstance {
        instance_id: id.to_string(),
        service_name: "test-service".to_string(),
        ip: ip.to_string(),
        port: 8080,
        metadata,
        weight: 100,
        sni_host: None,
    })
}

#[test]
fn test_traffic_lane_config_defaults() {
    let json = serde_json::json!({});
    let cfg: TrafficLaneConfig = serde_json::from_value(json).unwrap();
    assert_eq!(cfg.meta_key, "lane");
    assert!(cfg.inject_headers);
    assert!(cfg.auto_fallback);
}

#[tokio::test]
async fn test_cascading_fallback_logic() {
    let mut fallback_chains = HashMap::new();
    fallback_chains.insert(
        "dev-feature-a".to_string(),
        vec!["staging".to_string(), "baseline".to_string()],
    );

    let plugin = TrafficLanePlugin::new(TrafficLaneConfig {
        meta_key: "lane".to_string(),
        rules: vec![],
        default_lane: None,
        fallback_chains,
        default_fallback_chain: vec!["staging".to_string(), "baseline".to_string()],
        inject_headers: true,
        lane_headers: default_lane_headers(),
        auto_fallback: true,
    })
    .unwrap();

    let inst_staging = make_instance("inst-1", "10.0.0.1", Some("staging"));
    let inst_baseline = make_instance("inst-2", "10.0.0.2", None);

    let mut instances = vec![inst_staging.clone(), inst_baseline.clone()];

    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        client
            .write_all(
                b"GET /api HTTP/1.1\r\nHost: localhost\r\nx-traffic-lane: dev-feature-a\r\n\r\n",
            )
            .await
            .unwrap();
    });
    session.read_request().await.unwrap();

    let mut ctx = PluginCtx::default();

    // 1. request_filter 识别到目标泳道为 dev-feature-a
    let _ = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await;

    // 2. upstream_peer_filter 执行级联降级：dev-feature-a (无) -> staging (有 inst-1)
    plugin
        .upstream_peer_filter(&mut session, &mut instances, &mut ctx)
        .unwrap();

    // 精准命中 staging 节点
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].ip, "10.0.0.1");
}

#[tokio::test]
async fn test_rule_matching_and_baggage_injection() {
    let mut header_matchers = HashMap::new();
    header_matchers.insert(
        "x-user-tier".to_string(),
        HeaderMatch::Exact("vip".to_string()),
    );

    let mut cookie_matchers = HashMap::new();
    cookie_matchers.insert(
        "env".to_string(),
        HeaderMatch::Exact("gray-test".to_string()),
    );

    let rule_vip = LaneRule {
        name: "vip-rule".to_string(),
        target_lane: "dev-vip".to_string(),
        order: 1,
        headers: header_matchers,
        query: HashMap::new(),
        cookies: HashMap::new(),
        percentage: None,
    };

    let rule_cookie = LaneRule {
        name: "cookie-rule".to_string(),
        target_lane: "dev-cookie".to_string(),
        order: 2,
        headers: HashMap::new(),
        query: HashMap::new(),
        cookies: cookie_matchers,
        percentage: None,
    };

    let plugin = TrafficLanePlugin::new(TrafficLaneConfig {
        meta_key: "lane".to_string(),
        rules: vec![rule_vip, rule_cookie],
        default_lane: Some("baseline".to_string()),
        fallback_chains: HashMap::new(),
        default_fallback_chain: vec!["baseline".to_string()],
        inject_headers: true,
        lane_headers: default_lane_headers(),
        auto_fallback: true,
    })
    .unwrap();

    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        client
            .write_all(b"GET /api HTTP/1.1\r\nHost: localhost\r\nCookie: session=123; env=gray-test\r\n\r\n")
            .await
            .unwrap();
    });
    session.read_request().await.unwrap();

    let mut ctx = PluginCtx::default();
    let _ = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await;

    // 验证 ctx 中的 active_lane 为 dev-cookie
    let state = ctx.get_state::<TrafficLaneState>().unwrap();
    assert_eq!(state.active_lane, "dev-cookie");

    // 验证注入的 header 与 baggage
    let req_header = session.req_header();
    assert_eq!(
        req_header
            .headers
            .get("x-traffic-lane")
            .unwrap()
            .to_str()
            .unwrap(),
        "dev-cookie"
    );
    assert_eq!(
        req_header.headers.get("baggage").unwrap().to_str().unwrap(),
        "lane=dev-cookie"
    );
}

#[tokio::test]
async fn test_auto_fallback_disabled_rejects() {
    let plugin = TrafficLanePlugin::new(TrafficLaneConfig {
        meta_key: "lane".to_string(),
        rules: vec![],
        default_lane: Some("non-existent-lane".to_string()),
        fallback_chains: HashMap::new(),
        default_fallback_chain: vec![],
        inject_headers: false,
        lane_headers: default_lane_headers(),
        auto_fallback: false,
    })
    .unwrap();

    let inst = make_instance("inst-1", "10.0.0.1", Some("other-lane"));
    let mut instances = vec![inst];

    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        client
            .write_all(b"GET /api HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
    });
    session.read_request().await.unwrap();

    let mut ctx = PluginCtx::default();
    let _ = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await;
    plugin
        .upstream_peer_filter(&mut session, &mut instances, &mut ctx)
        .unwrap();

    // 禁用降级且无可用节点时，实例列表应当被清空
    assert_eq!(instances.len(), 0);
}

#[tokio::test]
async fn test_baggage_replacement_preserves_other_keys() {
    let plugin = TrafficLanePlugin::new(TrafficLaneConfig {
        meta_key: "lane".to_string(),
        rules: vec![],
        default_lane: Some("lane-new".to_string()),
        fallback_chains: HashMap::new(),
        default_fallback_chain: vec![],
        inject_headers: true,
        lane_headers: vec!["x-custom-lane".to_string()], // 避开读 baggage 防止被 extract 抢先
        auto_fallback: true,
    })
    .unwrap();

    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        client
            .write_all(b"GET /api HTTP/1.1\r\nHost: localhost\r\nbaggage: userId=10086,lane=old-lane,env=prod\r\n\r\n")
            .await
            .unwrap();
    });
    session.read_request().await.unwrap();

    let mut ctx = PluginCtx::default();
    let _ = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await;

    let req_header = session.req_header();
    let baggage = req_header.headers.get("baggage").unwrap().to_str().unwrap();

    // 验证旧的 lane=old-lane 被剔除，userId 与 env 被保留，新的 lane=lane-new 成功追加
    assert!(baggage.contains("userId=10086"));
    assert!(baggage.contains("env=prod"));
    assert!(baggage.contains("lane=lane-new"));
    assert!(!baggage.contains("old-lane"));
}
