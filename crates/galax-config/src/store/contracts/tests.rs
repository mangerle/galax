use std::collections::{BTreeMap, HashMap};

use super::diff::{diff_configs, diff_for_declared_mask};
use super::traits::ChangeMask;
use galax_model::DiscoveryConfig;
use galax_model::PluginDefinition;
use galax_model::RouteDefinition;
use galax_model::{
    CertificateConfig, DomainConfig, DynamicConfig, HttpsMode, McpServiceConfig, OpenapiConfig,
    OpenapiLocation, RuntimeConfig,
};
use galax_model::{LbPolicy, ServiceConfig};

fn route(id: &str, uri: &str) -> RouteDefinition {
    RouteDefinition::new(id, uri)
}

fn service(policy: LbPolicy) -> ServiceConfig {
    ServiceConfig {
        lb_policy: policy,
        protocol: Default::default(),
        tls: false,
        health_check: None,
        timeout: None,
        retry: None,
        upstream_tls: None,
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
                path: "/tmp/spec.yaml".to_string(),
            },
            include: vec![],
            exclude: vec![],
        },
        upstream: None,
        tool_governance: Default::default(),
    }
}

#[test]
fn test_diff_unchanged_produces_empty_mask() {
    let cfg = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![route("r1", "lb://a"), route("r2", "lb://b")],
        ..Default::default()
    });
    let (mask, disc) = diff_configs(&cfg, &cfg);
    assert!(mask.is_empty());
    assert!(disc.is_empty());
}

#[test]
fn test_diff_route_content_and_order_changes() {
    let prev = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![route("r1", "lb://a"), route("r2", "lb://b")],
        ..Default::default()
    });
    let mut updated = prev.clone();
    updated.routes[0].uri = "lb://a-v2".to_string();
    let (mask, _) = diff_configs(&prev, &updated);
    assert_eq!(mask, ChangeMask::ROUTES);

    let reordered = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![route("r2", "lb://b"), route("r1", "lb://a")],
        ..Default::default()
    });
    let (mask_order, _) = diff_configs(&prev, &reordered);
    assert_eq!(mask_order, ChangeMask::ROUTES);
}

#[test]
fn test_diff_global_plugins_order_change_detected() {
    let p1 = PluginDefinition {
        name: "RequestId".to_string(),
        args: None,
        order: 0,
    };
    let p2 = PluginDefinition {
        name: "Cors".to_string(),
        args: None,
        order: 0,
    };
    let prev = DynamicConfig::from_runtime(RuntimeConfig {
        global_plugins: vec![p1.clone(), p2.clone()],
        ..Default::default()
    });
    let new = DynamicConfig::from_runtime(RuntimeConfig {
        global_plugins: vec![p2, p1],
        ..Default::default()
    });
    let (mask, _) = diff_configs(&prev, &new);
    assert_eq!(mask, ChangeMask::GLOBAL_PLUGINS);
}

#[test]
fn test_diff_mcp_global_change_is_selective() {
    let prev = DynamicConfig::default();
    let mut new = prev.clone();
    new.mcp.path_prefix = "/custom-mcp".to_string();
    let (mask, _) = diff_configs(&prev, &new);
    assert_eq!(mask, ChangeMask::MCP);
    assert!(!mask.contains(ChangeMask::FULL_RELOAD));
}

#[test]
fn test_diff_services_domains_certs_mcp() {
    let prev = DynamicConfig::from_runtime(RuntimeConfig {
        services: BTreeMap::from([("s1".to_string(), service(LbPolicy::RoundRobin))]),
        domains: vec![DomainConfig {
            host: "a.com".to_string(),
            certificate_id: None,
            https_mode: HttpsMode::Off,
            client_auth: None,
        }],
        certificates: vec![CertificateConfig {
            id: "c1".to_string(),
            cert: "/c.pem".to_string(),
            key: "/c.key".into(),
        }],
        mcp_services: vec![mcp_service("m1")],
        ..Default::default()
    });
    let mut new = prev.clone();
    new.services.get_mut("s1").unwrap().lb_policy = LbPolicy::Random;
    new.domains.clear();
    new.certificates[0].cert = "/c2.pem".to_string();
    new.mcp_services.clear();

    let (mask, _) = diff_configs(&prev, &new);
    assert!(mask.contains(ChangeMask::SERVICES));
    assert!(mask.contains(ChangeMask::TLS));
    assert!(mask.contains(ChangeMask::MCP));
    assert!(!mask.contains(ChangeMask::ROUTES));
}

#[test]
fn test_diff_static_sites_is_selective() {
    use galax_model::StaticSiteConfig;
    let prev = DynamicConfig::from_runtime(RuntimeConfig {
        static_sites: vec![StaticSiteConfig {
            id: "web".to_string(),
            root: "/data/web".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    });
    let mut new = prev.clone();
    new.static_sites[0].root = "/data/web-v2".to_string();
    let (mask, _) = diff_configs(&prev, &new);
    assert_eq!(mask, ChangeMask::STATIC_SITES);
    assert!(!mask.contains(ChangeMask::ROUTES));
    assert!(!mask.contains(ChangeMask::FULL_RELOAD));
}

#[test]
fn test_diff_discovery_sources() {
    let s1 = DiscoveryConfig::Static {
        id: "src-1".to_string(),
        enabled: true,
        services: HashMap::new(),
    };
    let s2 = DiscoveryConfig::Nacos {
        id: "src-2".to_string(),
        enabled: true,
        server_addr: "http://127.0.0.1:8848".to_string(),
        namespace: None,
        group: None,
        username: None,
        password: None,
    };
    let s2_updated = DiscoveryConfig::Nacos {
        id: "src-2".to_string(),
        enabled: true,
        server_addr: "http://127.0.0.1:9848".to_string(),
        namespace: None,
        group: None,
        username: None,
        password: None,
    };
    let prev = DynamicConfig::from_runtime(RuntimeConfig {
        discovery_sources: vec![s1, s2],
        ..Default::default()
    });
    let new = DynamicConfig::from_runtime(RuntimeConfig {
        discovery_sources: vec![s2_updated.clone()],
        ..Default::default()
    });
    let (mask, disc) = diff_configs(&prev, &new);
    assert_eq!(mask, ChangeMask::DISCOVERY);
    assert_eq!(disc.upserted, vec![s2_updated]);
    assert_eq!(disc.deleted, vec!["src-1".to_string()]);
}

#[test]
fn test_diff_for_declared_mask_skips_unrelated_dimensions() {
    let prev = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![route("r1", "lb://a")],
        services: BTreeMap::from([("svc".to_string(), service(LbPolicy::RoundRobin))]),
        discovery_sources: vec![DiscoveryConfig::Static {
            id: "src-a".to_string(),
            enabled: true,
            services: HashMap::new(),
        }],
        ..Default::default()
    });
    let mut next = prev.clone();
    next.routes.push(route("r2", "lb://b"));
    next.services
        .insert("svc2".to_string(), service(LbPolicy::Random));

    let (mask, discovery) = diff_for_declared_mask(&prev, &next, ChangeMask::ROUTES);
    assert_eq!(mask, ChangeMask::ROUTES, "声明维度之外的改动不计入掩码");
    assert!(discovery.is_empty());

    next.discovery_sources = vec![DiscoveryConfig::Static {
        id: "src-b".to_string(),
        enabled: true,
        services: HashMap::new(),
    }];
    let (mask, discovery) = diff_for_declared_mask(&prev, &next, ChangeMask::DISCOVERY);
    assert!(mask.contains(ChangeMask::DISCOVERY));
    assert_eq!(discovery.upserted.len(), 1);
    assert_eq!(discovery.deleted, vec!["src-a".to_string()]);
}
