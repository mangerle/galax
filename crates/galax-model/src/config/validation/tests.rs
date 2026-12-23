use std::collections::BTreeMap;

use super::*;
use crate::config::ConfigValidationError;
use crate::config::models::{HttpsMode, McpServiceConfig, OpenapiConfig, OpenapiLocation};
use crate::plugin::PluginDefinition;
use crate::predicates::Predicates;
use crate::route::RouteDefinition;
use crate::service::{HealthCheckConfig, HealthCheckType, LbPolicy, ServiceConfig};

fn assert_validation_error(error: ConfigValidationError) {
    assert!(!error.message().is_empty());
}

fn dummy_route(id: &str, path: &str) -> RouteDefinition {
    RouteDefinition {
        id: id.to_string(),
        uri: "lb://svc".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec![path.to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        static_mount: None,
        timeout: None,
        retry: None,
        grpc_web: false,
    }
}

#[test]
fn test_validate_services_valid() {
    let mut services = BTreeMap::new();
    let svc = ServiceConfig {
        lb_policy: LbPolicy::RoundRobin,
        health_check: Some(HealthCheckConfig {
            check_type: HealthCheckType::Http,
            path: "/health".to_string(),
            interval_secs: 5,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            parallel: false,
        }),
        ..Default::default()
    };
    services.insert("user-service".to_string(), svc);

    assert!(validate_services(&services).is_ok());
}

#[test]
fn test_validate_services_invalid_health_check() {
    let mut services = BTreeMap::new();
    let svc = ServiceConfig {
        health_check: Some(HealthCheckConfig {
            check_type: HealthCheckType::Http,
            path: "health_without_slash".to_string(),
            interval_secs: 0,
            timeout_ms: 1000,
            consecutive_success: 2,
            consecutive_failure: 3,
            parallel: false,
        }),
        ..Default::default()
    };
    services.insert("user-service".to_string(), svc);

    let err = validate_services(&services).unwrap_err();
    assert_validation_error(err);
}

#[test]
fn test_validate_returns_store_error_validation() {
    let cfg = RuntimeConfig {
        global_plugins: vec![PluginDefinition {
            name: "   ".to_string(),
            args: None,
            order: 0,
        }],
        ..Default::default()
    };
    let err = cfg.validate().unwrap_err();
    assert_validation_error(err);
}

#[test]
fn test_validate_route_rejects_non_trailing_wildcard_and_empty_plugin() {
    let bad_wildcard = dummy_route("r1", "/api/**/detail");
    let err = validate_route_entity(&bad_wildcard).unwrap_err();
    assert_validation_error(err);

    let mut bad_plugin = dummy_route("r2", "/api/**");
    bad_plugin.plugins.push(PluginDefinition {
        name: "".to_string(),
        args: None,
        order: 0,
    });
    let err2 = validate_route_entity(&bad_plugin).unwrap_err();
    assert_validation_error(err2);
}

#[test]
fn test_validate_route_rejects_empty_method_predicate() {
    let mut empty_methods = dummy_route("r-empty-method", "/api/**");
    empty_methods.predicates.method = Some(vec![]);
    assert_validation_error(validate_route_entity(&empty_methods).unwrap_err());

    let mut blank_method = dummy_route("r-blank-method", "/api/**");
    blank_method.predicates.method = Some(vec!["   ".to_string()]);
    assert_validation_error(validate_route_entity(&blank_method).unwrap_err());
}

#[test]
fn test_validate_mcp_rejects_empty_id() {
    let svc = McpServiceConfig {
        id: "   ".to_string(),
        enabled: true,
        base_path: None,
        upstream: None,
        openapi: OpenapiConfig {
            source: OpenapiLocation::Inline {
                content: "openapi: 3.0.0".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        description: None,
        tool_governance: Default::default(),
    };
    let err = validate_mcp_entity(&svc, "/mcp-servers").unwrap_err();
    assert_validation_error(err);
}

#[test]
fn test_validate_cert_and_domain_reject_whitespace() {
    let cert = CertificateConfig {
        id: "c1".to_string(),
        cert: "   ".to_string(),
        key: "key".into(),
    };
    assert_validation_error(validate_certificate_entity(&cert).unwrap_err());

    let domain = DomainConfig {
        host: "api.example.com".to_string(),
        certificate_id: Some("   ".to_string()),
        https_mode: crate::HttpsMode::Off,
        client_auth: None,
    };
    assert_validation_error(validate_domain_entity(&domain).unwrap_err());
}

#[test]
fn test_lb_policy_deserializes_aliases_and_empty_default() {
    assert_eq!(
        serde_json::from_str::<LbPolicy>(r#""wrr""#).unwrap(),
        LbPolicy::WeightedRoundRobin
    );
    assert_eq!(
        serde_json::from_str::<LbPolicy>(r#""KETAMA""#).unwrap(),
        LbPolicy::ConsistentHash
    );
    assert_eq!(
        serde_json::from_str::<LbPolicy>(r#""""#).unwrap(),
        LbPolicy::RoundRobin
    );
    assert!(serde_json::from_str::<LbPolicy>(r#""unknown_algo""#).is_err());
}

#[test]
fn test_domain_uniqueness_is_ascii_case_insensitive() {
    let cfg = RuntimeConfig {
        domains: vec![
            DomainConfig {
                host: "API.Example.com".to_string(),
                certificate_id: None,
                https_mode: HttpsMode::Off,
                client_auth: None,
            },
            DomainConfig {
                host: "api.example.COM".to_string(),
                certificate_id: None,
                https_mode: HttpsMode::Off,
                client_auth: None,
            },
        ],
        ..Default::default()
    };
    let err = cfg.validate().expect_err("大小写不同的同一域名应判定重复");
    assert_validation_error(err);
}

#[test]
fn test_domain_force_https_requires_certificate_id() {
    let invalid = DomainConfig {
        host: "secure.example.com".to_string(),
        certificate_id: None,
        https_mode: HttpsMode::Force,
        client_auth: None,
    };
    assert_validation_error(
        validate_domain_entity(&invalid).expect_err("强制 HTTPS 缺少证书标识必须校验失败"),
    );

    let valid = DomainConfig {
        host: "secure.example.com".to_string(),
        certificate_id: Some("cert-1".to_string()),
        https_mode: HttpsMode::Force,
        client_auth: None,
    };
    validate_domain_entity(&valid).expect("绑定证书的强制 HTTPS 域名应校验通过");
}

#[test]
fn test_domain_client_auth_validation() {
    use crate::{ClientAuthMode, DomainClientAuthConfig};

    let missing_ca = DomainConfig {
        host: "mtls.example.com".to_string(),
        certificate_id: Some("cert-1".to_string()),
        https_mode: HttpsMode::On,
        client_auth: Some(DomainClientAuthConfig {
            mode: ClientAuthMode::Required,
            ca_cert: None,
            verify_depth: None,
            forward_headers: true,
        }),
    };
    assert_validation_error(validate_domain_entity(&missing_ca).unwrap_err());

    let missing_cert = DomainConfig {
        host: "mtls.example.com".to_string(),
        certificate_id: None,
        https_mode: HttpsMode::On,
        client_auth: Some(DomainClientAuthConfig {
            mode: ClientAuthMode::Optional,
            ca_cert: Some("-----BEGIN CERTIFICATE-----\n...".to_string()),
            verify_depth: None,
            forward_headers: true,
        }),
    };
    assert_validation_error(validate_domain_entity(&missing_cert).unwrap_err());

    let valid = DomainConfig {
        host: "mtls.example.com".to_string(),
        certificate_id: Some("cert-1".to_string()),
        https_mode: HttpsMode::On,
        client_auth: Some(DomainClientAuthConfig {
            mode: ClientAuthMode::Required,
            ca_cert: Some("/etc/ssl/client-ca.pem".to_string()),
            verify_depth: Some(3),
            forward_headers: true,
        }),
    };
    validate_domain_entity(&valid).expect("合法 mTLS 配置应校验通过");
}

#[test]
fn test_static_mount_validation_contract() {
    use crate::static_site::StaticMountMode;

    let mut static_alias = dummy_route("static-alias", "/test/**");
    static_alias.uri = "static://web".to_string();
    static_alias.static_mount = Some(StaticMountMode::Alias);
    validate_route_entity(&static_alias).expect("静态路由 alias 挂载应校验通过");

    let mut non_static_mount = dummy_route("lb-mount", "/test/**");
    non_static_mount.static_mount = Some(StaticMountMode::Root);
    assert_validation_error(
        validate_route_entity(&non_static_mount)
            .expect_err("非 static:// 路由不得配置 static_mount"),
    );

    let mut mixed_depth = dummy_route("mixed-depth", "/test/**");
    mixed_depth.uri = "static://web".to_string();
    mixed_depth.predicates.path = Some(vec!["/test/**".to_string(), "/v1/test/**".to_string()]);
    mixed_depth.static_mount = Some(StaticMountMode::Alias);
    assert_validation_error(
        validate_route_entity(&mixed_depth)
            .expect_err("alias 路由所有 path 断言的前缀段数不一致必须拒绝"),
    );
}

#[test]
fn test_domain_and_route_host_pattern_validation_rejects_malformed_values() {
    let base = DomainConfig {
        host: "api.example.com".to_string(),
        certificate_id: None,
        https_mode: HttpsMode::Off,
        client_auth: None,
    };
    for invalid in [
        " api.example.com",
        "api.example.com ",
        "api.example.com:443",
        "api.example.com/path",
        "foo*.example.com",
        "*",
        "*.example.com.",
        "*.example.com",
        "api..example.com",
    ] {
        let mut domain = base.clone();
        domain.host = invalid.to_string();
        let expected_ok = invalid == "*.example.com";
        assert_eq!(
            validate_domain_entity(&domain).is_ok(),
            expected_ok,
            "域名 [{}] 校验结果不符合预期",
            invalid
        );
    }

    let mut route = dummy_route("host-check", "/**");
    route.predicates.host = Some(vec!["bad*.example.com".to_string()]);
    assert!(validate_route_entity(&route).is_err());
    route.predicates.host = Some(vec!["*".to_string()]);
    assert!(validate_route_entity(&route).is_err());
    route.predicates.host = Some(vec!["api.example.com".to_string()]);
    assert!(validate_route_entity(&route).is_ok());

    route.predicates.host = None;
    route.predicates.header = Some(std::collections::HashMap::from([(
        "Bad Header".to_string(),
        crate::predicates::HeaderMatch::Exact("x".to_string()),
    )]));
    assert!(validate_route_entity(&route).is_err());
}
