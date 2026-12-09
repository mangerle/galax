use super::*;
use galax_common::predicates::HeaderMatch;

fn make_instance(id: &str, ip: &str, tag_key: &str, tag_val: Option<&str>) -> Arc<ServiceInstance> {
    let mut metadata = HashMap::new();
    if let Some(v) = tag_val {
        metadata.insert(tag_key.to_string(), v.to_string());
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
fn test_traffic_routing_config_defaults_and_validation() {
    let json = serde_json::json!({});
    let cfg: TrafficRoutingConfig = serde_json::from_value(json).unwrap();
    assert_eq!(cfg.meta_key, "lane");
    assert!(cfg.inject_headers);
    assert!(cfg.auto_fallback);
    assert_eq!(
        cfg.routing_headers,
        vec![
            "x-traffic-lane",
            "x-traffic-color",
            "x-gray-version",
            "baggage"
        ]
    );

    let bad_cfg = TrafficRoutingConfig {
        meta_key: " ".to_string(),
        rules: vec![],
        default_tag: None,
        fallback_chains: HashMap::new(),
        default_fallback_chain: vec![],
        inject_headers: true,
        routing_headers: default_routing_headers(),
        auto_fallback: true,
    };
    assert!(TrafficRoutingPlugin::new(bad_cfg).is_err());
}

#[tokio::test]
async fn test_cascading_fallback_logic() {
    let mut fallback_chains = HashMap::new();
    fallback_chains.insert(
        "dev-feature-a".to_string(),
        vec!["staging".to_string(), "baseline".to_string()],
    );

    let plugin = TrafficRoutingPlugin::new(TrafficRoutingConfig {
        meta_key: "lane".to_string(),
        rules: vec![],
        default_tag: None,
        fallback_chains,
        default_fallback_chain: vec!["staging".to_string(), "baseline".to_string()],
        inject_headers: true,
        routing_headers: default_routing_headers(),
        auto_fallback: true,
    })
    .unwrap();

    let inst_staging = make_instance("inst-1", "10.0.0.1", "lane", Some("staging"));
    let inst_baseline = make_instance("inst-2", "10.0.0.2", "lane", None);
    let raw = [inst_staging, inst_baseline];
    let mut candidates = PeerCandidates::from_indexed(raw.iter().map(|i| i.as_ref()).enumerate());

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
    let _ = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await;
    plugin
        .upstream_peer_filter(&mut session, &mut candidates, &mut ctx)
        .unwrap();

    let kept: Vec<_> = candidates.iter().collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].ip, "10.0.0.1");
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

    let rule_vip = RoutingRule {
        name: "vip-users".to_string(),
        target_tag: "vip-canary".to_string(),
        order: 10,
        headers: header_matchers,
        query: HashMap::new(),
        cookies: HashMap::new(),
        percentage: None,
    };

    let rule_cookie = RoutingRule {
        name: "cookie-gray".to_string(),
        target_tag: "gray-lane".to_string(),
        order: 20,
        headers: HashMap::new(),
        query: HashMap::new(),
        cookies: cookie_matchers,
        percentage: None,
    };

    let plugin = TrafficRoutingPlugin::new(TrafficRoutingConfig {
        meta_key: "lane".to_string(),
        rules: vec![rule_cookie, rule_vip],
        default_tag: Some("baseline".to_string()),
        fallback_chains: HashMap::new(),
        default_fallback_chain: vec![],
        inject_headers: true,
        routing_headers: default_routing_headers(),
        auto_fallback: true,
    })
    .unwrap();

    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        client
            .write_all(
                b"GET /order HTTP/1.1\r\nHost: localhost\r\nx-user-tier: vip\r\nCookie: env=gray-test\r\nbaggage: trace=123, foo=bar\r\n\r\n",
            )
            .await
            .unwrap();
    });
    session.read_request().await.unwrap();

    let mut ctx = PluginCtx::default();
    let _ = plugin
        .request_filter(&mut session, &mut ctx)
        .resolve()
        .await;

    let state = ctx.get_state::<TrafficRoutingState>().unwrap();
    assert_eq!(state.active_tag, "vip-canary");
    assert_eq!(
        session
            .req_header()
            .headers
            .get("x-traffic-lane")
            .unwrap()
            .to_str()
            .unwrap(),
        "vip-canary"
    );
    let baggage = session
        .req_header()
        .headers
        .get("baggage")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(baggage.contains("trace=123"));
    assert!(baggage.contains("foo=bar"));
    assert!(baggage.contains("lane=vip-canary"));
}

#[tokio::test]
async fn test_disable_auto_fallback_rejects_request() {
    let plugin = TrafficRoutingPlugin::new(TrafficRoutingConfig {
        meta_key: "color".to_string(),
        rules: vec![],
        default_tag: None,
        fallback_chains: HashMap::new(),
        default_fallback_chain: vec![],
        inject_headers: false,
        routing_headers: vec!["x-traffic-color".to_string()],
        auto_fallback: false,
    })
    .unwrap();

    let inst_other = make_instance("inst-1", "10.0.0.1", "color", Some("blue"));
    let raw = [inst_other];
    let mut candidates = PeerCandidates::from_indexed(raw.iter().map(|i| i.as_ref()).enumerate());

    let (mut client, server) = tokio::io::duplex(1024);
    let stream: pingora::protocols::Stream = Box::new(server);
    let mut session = Session::new_h1(stream);

    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        client
            .write_all(b"GET /api HTTP/1.1\r\nHost: localhost\r\nx-traffic-color: green\r\n\r\n")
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
        .upstream_peer_filter(&mut session, &mut candidates, &mut ctx)
        .unwrap();

    assert!(candidates.is_empty());
}
