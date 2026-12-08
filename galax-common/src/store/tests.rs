use super::diff::diff_configs;
use super::traits::ConfigEvent;
use crate::config::{
    CertificateConfig, DomainConfig, DynamicConfig, HttpsMode, McpServiceConfig, OpenapiConfig,
    OpenapiLocation,
};
use crate::discovery::DiscoveryConfig;
use crate::route::RouteDefinition;
use crate::service::{LbPolicy, ServiceConfig};
use std::collections::{BTreeMap, HashMap};

fn route(id: &str, uri: &str) -> RouteDefinition {
    RouteDefinition::new(id, uri)
}

fn service(lb_policy: &str) -> ServiceConfig {
    ServiceConfig {
        lb_policy: lb_policy.parse().unwrap(),
        protocol: Default::default(),
        tls: false,
        health_check: None,
        timeout: None,
    }
}

fn mcp_service(id: &str) -> McpServiceConfig {
    McpServiceConfig {
        id: id.to_string(),
        enabled: true,
        description: None,
        base_path: None,
        openapi: OpenapiConfig {
            source: OpenapiLocation::Local {
                path: "/tmp/openapi.yaml".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: None,
    }
}

fn disc_static(id: &str, svc: &str) -> DiscoveryConfig {
    DiscoveryConfig::Static {
        id: id.to_string(),
        enabled: true,
        services: HashMap::from([(
            svc.to_string(),
            vec![crate::ServiceInstance {
                instance_id: format!("{}#{}", svc, id),
                service_name: svc.to_string(),
                ip: "127.0.0.1".to_string(),
                port: 8080,
                metadata: HashMap::new(),
                weight: 100,
                active_conns: Default::default(),
            }],
        )]),
    }
}

fn disc_nacos(id: &str, addr: &str) -> DiscoveryConfig {
    DiscoveryConfig::Nacos {
        id: id.to_string(),
        enabled: true,
        server_addr: addr.to_string(),
        namespace: None,
        group: None,
        username: None,
        password: None,
    }
}

#[test]
fn test_diff_route_created_updated_deleted() {
    let prev = DynamicConfig {
        routes: vec![route("a", "lb://a"), route("b", "lb://b")],
        ..Default::default()
    };
    let mut new = prev.clone();
    new.routes[1].uri = "lb://b-v2".to_string(); // b 更新
    new.routes.push(route("c", "lb://c")); // c 新增
    new.routes.remove(0); // a 删除

    let events = diff_configs(&prev, &new);
    assert_eq!(events.len(), 3);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteUpdated(r) if r.id == "b"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteCreated(r) if r.id == "c"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteDeleted(id) if id == "a"))
    );
}

#[test]
fn test_diff_unchanged_produces_no_events() {
    let cfg = DynamicConfig {
        routes: vec![route("a", "lb://a")],
        ..Default::default()
    };
    assert!(diff_configs(&cfg, &cfg.clone()).is_empty());
}

#[test]
fn test_diff_pure_deletion_no_spurious_route_updated() {
    let prev = DynamicConfig {
        routes: vec![route("a", "lb://a"), route("b", "lb://b")],
        ..Default::default()
    };
    let mut new = prev.clone();
    new.routes.remove(0);

    let events = diff_configs(&prev, &new);
    assert_eq!(events.len(), 1, "纯删除应只产出 RouteDeleted");
    assert!(
        matches!(&events[0], ConfigEvent::RouteDeleted(id) if id == "a"),
        "事件应为 RouteDeleted(a),实际: {:?}",
        events
    );
}

#[test]
fn test_diff_pure_reorder_still_emits_route_updated() {
    let prev = DynamicConfig {
        routes: vec![route("a", "lb://a"), route("b", "lb://b")],
        ..Default::default()
    };
    let mut new = prev.clone();
    new.routes.reverse();

    let events = diff_configs(&prev, &new);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::RouteOrderChanged(ids) if ids == &["b", "a"])),
        "纯重排必须产出 RouteOrderChanged,实际: {:?}",
        events
    );
}

#[test]
fn test_diff_mcp_global_change_degrades_to_full_reload() {
    let prev = DynamicConfig::default();
    let mut new = DynamicConfig {
        routes: vec![route("a", "lb://a")],
        ..Default::default()
    };
    new.mcp.path_prefix = "/custom".to_string();

    let events = diff_configs(&prev, &new);
    assert_eq!(events.len(), 1);
    assert!(
        matches!(&events[0], ConfigEvent::FullReload(cfg) if cfg.mcp.path_prefix == "/custom" && cfg.routes.len() == 1)
    );
}

#[test]
fn test_diff_services_domains_certs_mcp() {
    let prev = DynamicConfig {
        services: BTreeMap::from([("s1".to_string(), service("round_robin"))]),
        domains: vec![DomainConfig {
            host: "a.com".to_string(),
            certificate_id: None,
            https_mode: HttpsMode::Off,
        }],
        certificates: vec![CertificateConfig {
            id: "c1".to_string(),
            cert: "/c.pem".to_string(),
            key: "/c.key".to_string(),
        }],
        mcp_services: vec![mcp_service("m1")],
        ..Default::default()
    };
    let mut new = prev.clone();
    new.services.get_mut("s1").unwrap().lb_policy = LbPolicy::Random;
    new.domains.clear();
    new.certificates[0].cert = "/c2.pem".to_string();
    new.mcp_services.clear();

    let events = diff_configs(&prev, &new);
    assert!(events.iter().any(|e| matches!(
        e,
        ConfigEvent::ServiceUpserted(name, cfg) if name == "s1" && cfg.lb_policy == LbPolicy::Random
    )));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::DomainDeleted(h) if h == "a.com"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::CertificateUpserted(c) if c.cert == "/c2.pem"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ConfigEvent::McpServiceDeleted(id) if id == "m1"))
    );
}

#[test]
fn test_diff_discovery_sources() {
    let prev = DynamicConfig {
        discovery_sources: vec![disc_static("s1", "a"), disc_nacos("n1", "x")],
        ..Default::default()
    };
    let new = DynamicConfig {
        discovery_sources: vec![disc_static("s1", "b"), disc_nacos("n2", "y")],
        ..Default::default()
    };
    let events = diff_configs(&prev, &new);
    assert_eq!(events.len(), 3);
    assert!(events.iter().any(|e| matches!(
        e,
        ConfigEvent::DiscoverySourceUpserted(d) if d.id() == "s1"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        ConfigEvent::DiscoverySourceUpserted(d) if d.id() == "n2"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        ConfigEvent::DiscoverySourceDeleted(id) if id == "n1"
    )));
}
