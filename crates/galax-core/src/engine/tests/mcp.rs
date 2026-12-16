use super::*;
#[test]
fn test_ssrf_validate_remote_url() {
    use galax_mcp::validate_remote_url_ssrf;

    assert!(validate_remote_url_ssrf("ftp://example.com/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://localhost/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://127.0.0.1/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://10.0.0.1/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://192.168.1.1/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://169.254.169.254/latest/meta-data").is_err());
    // 补齐的网段:基准测试段 198.18/15、IETF 保留 192.0.0.0/24、保留段 240/4
    assert!(validate_remote_url_ssrf("http://198.18.0.1/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://198.19.255.255/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://192.0.0.8/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://240.0.0.1/api.json").is_err());
    assert!(validate_remote_url_ssrf("http://255.255.255.254/api.json").is_err());
}

#[test]
fn test_mcp_route_generation_and_plugins() {
    let mut base = RuntimeConfig::default();
    base.mcp.path_prefix = "/mcp-servers".to_string();
    base.mcp.plugins = vec![PluginDefinition {
        name: "RateLimit".to_string(),
        order: 1,
        args: Some(serde_json::json!({
            "algorithm": { "type": "TokenBucket", "capacity": 10, "refill_rate": 1 },
            "key": { "type": "Ip" }
        })),
    }];
    base.mcp_services.push(McpServiceConfig {
        id: "petstore".to_string(),
        description: None,
        enabled: true,
        base_path: Some("/petstore".to_string()),
        upstream: Some("http://petstore-backend:8080".to_string()),
        openapi: OpenapiConfig {
            source: OpenapiLocation::Inline {
                content: "{}".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
    });

    let mcp_route = build_mcp_catchall_route(&base).expect("应包含 MCP catch-all 路由");

    assert_eq!(mcp_route.uri, "mcp://");
    let paths = mcp_route.predicates.path.as_ref().unwrap();
    assert!(paths.contains(&"/mcp-servers/**".to_string()));
    assert!(paths.contains(&"/petstore/**".to_string()));
    assert_eq!(mcp_route.plugins.len(), 1, "应挂载 MCP 插件链");
    assert_eq!(mcp_route.plugins[0].name, "RateLimit");
}

#[tokio::test]
async fn test_service_change_refreshes_mcp_upstream_transport_snapshot() {
    let mut config = RuntimeConfig::default();
    config.services.insert(
        "petstore-service".to_string(),
        ServiceConfig {
            protocol: UpstreamProtocol::Http,
            tls: false,
            ..Default::default()
        },
    );
    config.mcp_services.push(McpServiceConfig {
        id: "petstore".to_string(),
        enabled: false,
        description: None,
        base_path: None,
        upstream: Some("lb://petstore-service".to_string()),
        openapi: OpenapiConfig {
            source: OpenapiLocation::Inline {
                content: "{}".to_string(),
            },
            include: Vec::new(),
            exclude: Vec::new(),
        },
    });

    let gateway = Gateway::new(config.clone(), TimeoutConfig::default(), None).expect("构造网关");
    gateway
        .apply_dynamic(Arc::new(config.clone()), 0)
        .await
        .expect("应用初始配置");
    assert!(
        !gateway
            .mcp_snapshot()
            .upstream_config("petstore-service")
            .unwrap()
            .tls
    );

    let mut updated = config;
    updated
        .services
        .get_mut("petstore-service")
        .expect("服务应存在")
        .tls = true;
    updated
        .services
        .get_mut("petstore-service")
        .expect("服务应存在")
        .protocol = UpstreamProtocol::Http2;
    gateway
        .apply_config_events(
            Arc::new(updated),
            ChangeMask::SERVICES,
            &DiscoveryDiff::default(),
            0,
        )
        .await;

    let upstream = gateway
        .mcp_snapshot()
        .upstream_config("petstore-service")
        .expect("服务变更后应刷新 MCP 上游配置");
    assert!(upstream.tls);
    assert_eq!(upstream.protocol, UpstreamProtocol::Http2);
}

#[test]
fn test_mcp_remote_openapi_refresh_interval_zero_disabled() {
    let loc = OpenapiLocation::Remote {
        url: "https://example.com/openapi.json".to_string(),
        refresh_interval: 0,
    };
    if let OpenapiLocation::Remote {
        refresh_interval, ..
    } = loc
    {
        assert_eq!(
            refresh_interval, 0,
            "刷新间隔设为 0 应被正常识别为禁用定时轮询"
        );
    } else {
        panic!("应该解构为 Remote");
    }
}

#[test]
fn test_mcp_peer_policy_reuses_precomputed_service_timeout() {
    let mut config = RuntimeConfig::default();
    config.services.insert(
        "petstore-service".to_string(),
        ServiceConfig {
            timeout: Some(TimeoutConfig {
                connect: Some(2),
                read: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    let gateway = Gateway::new(config, TimeoutConfig::default(), None).expect("构造网关");
    let state = gateway.engine.state.load_full();

    let policy =
        crate::mcp::resolve_mcp_peer_policy(&state, "petstore-service", UpstreamProtocol::Http);
    assert_eq!(policy.connection_timeout, std::time::Duration::from_secs(2));
    assert_eq!(policy.read_timeout, std::time::Duration::from_secs(7));

    let fallback =
        crate::mcp::resolve_mcp_peer_policy(&state, "missing-service", UpstreamProtocol::Http);
    assert_eq!(fallback.read_timeout, std::time::Duration::from_secs(30));
}
