use super::*;

#[test]
fn test_traffic_mirror_config_deserialization() {
    let json = serde_json::json!({
        "target": "http://127.0.0.1:9090",
        "sample_rate": 0.5,
        "mirror_body": true,
        "body_limit": 2048,
        "timeout_secs": 3,
        "max_concurrent_mirrors": 512,
        "strip_headers": ["x-custom-secret"]
    });
    let config: TrafficMirrorConfig = serde_json::from_value(json).unwrap();
    assert_eq!(config.target, "http://127.0.0.1:9090");
    assert_eq!(config.sample_rate, 0.5);
    assert!(config.mirror_body);
    assert_eq!(config.body_limit, 2048);
    assert_eq!(config.timeout_secs, 3);
    assert_eq!(config.max_concurrent_mirrors, 512);
    assert_eq!(config.strip_headers, vec!["x-custom-secret"]);
}

#[test]
fn test_traffic_mirror_default_config() {
    let json = serde_json::json!({
        "target": "http://shadow-host:8080"
    });
    let config: TrafficMirrorConfig = serde_json::from_value(json).unwrap();
    assert_eq!(config.sample_rate, 1.0);
    assert!(!config.mirror_body);
    assert_eq!(config.body_limit, 1024 * 1024);
    assert_eq!(config.timeout_secs, 5);
    assert_eq!(config.max_concurrent_mirrors, 1024);
    assert!(config.strip_headers.is_empty());
}

#[test]
fn test_traffic_mirror_invalid_target() {
    let json = serde_json::json!({
        "target": "ftp://invalid-target:21"
    });
    let config: TrafficMirrorConfig = serde_json::from_value(json).unwrap();
    let plugin = TrafficMirrorPlugin::new(config);
    assert!(plugin.is_err());
}

#[test]
fn test_traffic_mirror_invalid_sample_rate() {
    let json = serde_json::json!({
        "target": "http://127.0.0.1:8080",
        "sample_rate": 1.5
    });
    let config: TrafficMirrorConfig = serde_json::from_value(json).unwrap();
    let plugin = TrafficMirrorPlugin::new(config);
    assert!(plugin.is_err());
}

#[test]
fn test_build_target_url() {
    let config = TrafficMirrorConfig {
        target: "http://shadow.example.com:8080/prefix".to_string(),
        sample_rate: 1.0,
        mirror_body: false,
        body_limit: 1024,
        timeout_secs: 5,
        max_concurrent_mirrors: 1024,
        strip_headers: Vec::new(),
    };
    let plugin = TrafficMirrorPlugin::new(config).unwrap();
    assert_eq!(
        plugin.build_target_url("/api/v1/users?page=1").as_deref(),
        Some("http://shadow.example.com:8080/prefix/api/v1/users?page=1")
    );

    let lb_cfg = TrafficMirrorConfig {
        target: "lb://shadow-svc".to_string(),
        sample_rate: 1.0,
        mirror_body: false,
        body_limit: 1024,
        timeout_secs: 5,
        max_concurrent_mirrors: 1024,
        strip_headers: Vec::new(),
    };
    assert!(TrafficMirrorPlugin::new(lb_cfg).is_ok());
}

#[test]
fn test_traffic_mirror_sensitive_headers_stripping() {
    let config = TrafficMirrorConfig {
        target: "http://shadow.example.com".to_string(),
        sample_rate: 1.0,
        mirror_body: false,
        body_limit: 1024,
        timeout_secs: 5,
        max_concurrent_mirrors: 1024,
        strip_headers: vec!["x-custom-token".to_string()],
    };
    let plugin = TrafficMirrorPlugin::new(config).unwrap();

    let mut src_headers = HeaderMap::new();
    src_headers.insert("Content-Type", "application/json".parse().unwrap());
    src_headers.insert("Authorization", "Bearer sensitive-jwt".parse().unwrap());
    src_headers.insert("Cookie", "session_id=12345".parse().unwrap());
    src_headers.insert("X-API-Key", "secret-key".parse().unwrap());
    src_headers.insert("X-Custom-Token", "custom-secret".parse().unwrap());
    src_headers.insert("Host", "example.com".parse().unwrap());

    let mirrored = plugin.build_mirror_headers(&src_headers);
    assert!(mirrored.get("Host").is_none());
    assert!(mirrored.get("Authorization").is_none());
    assert!(mirrored.get("Cookie").is_none());
    assert!(mirrored.get("X-API-Key").is_none());
    assert!(mirrored.get("X-Custom-Token").is_none());
    assert_eq!(mirrored.get("Content-Type").unwrap(), "application/json");
    assert_eq!(mirrored.get("x-mirror").unwrap(), "true");
}

#[test]
fn test_load_balance_target_uses_injected_build_context() {
    struct TestResolver;

    impl ServiceEndpointResolver for TestResolver {
        fn resolve_service_base_url(&self, service: &str, is_tls: bool) -> Option<String> {
            (service == "shadow-svc").then(|| {
                if is_tls {
                    "https://127.0.0.1:8443".to_string()
                } else {
                    "http://127.0.0.1:8080".to_string()
                }
            })
        }
    }

    let cfg = TrafficMirrorConfig {
        target: "lb://shadow-svc".to_string(),
        sample_rate: 1.0,
        mirror_body: false,
        body_limit: 1024,
        timeout_secs: 5,
        max_concurrent_mirrors: 1024,
        strip_headers: Vec::new(),
    };
    let plugin_no_resolver = TrafficMirrorPlugin::new(cfg.clone()).expect("构造流量镜像插件");
    assert!(plugin_no_resolver.build_target_url("/api").is_none());

    let plugin = TrafficMirrorPlugin::with_context(
        cfg,
        &PluginBuildContext::new(Some(Arc::new(TestResolver))),
    )
    .expect("构造带解析器的流量镜像插件");
    assert_eq!(
        plugin.build_target_url("/api").as_deref(),
        Some("http://127.0.0.1:8080/api")
    );
}
