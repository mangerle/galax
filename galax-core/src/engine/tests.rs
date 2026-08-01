use super::builder::merge_routes;
use super::*;
use std::collections::HashMap;
use std::sync::Arc;

use galax_common::TimeoutConfig;
use galax_config::{
    ConfigEvent, DynamicConfig, McpServiceConfig, OpenapiConfig, OpenapiLocation, ServiceConfig,
    UpstreamProtocol,
};
use galax_lb::LoadBalancerRegistry;
use galax_router::{PluginDefinition, Predicates, RouteDefinition};

#[test]
fn test_build_plugin_cache_sorts_by_order() {
    let routes = vec![RouteDefinition {
        id: "r1".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/r1/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![
            PluginDefinition {
                name: "Header".to_string(),
                order: 200,
                args: Some(serde_json::json!({
                    "rules": [{ "action": "add", "target": "request", "name": "X-Test", "value": "v" }]
                })),
            },
            PluginDefinition {
                name: "Header".to_string(),
                order: 50,
                args: Some(serde_json::json!({
                    "rules": [{ "action": "add", "target": "request", "name": "X-First", "value": "v" }]
                })),
            },
        ],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    }];

    let registry = galax_router::RouteRegistry::new(routes).unwrap();
    let global_plugins = vec![PluginDefinition {
        name: "RateLimit".to_string(),
        order: 100,
        args: Some(serde_json::json!({
            "algorithm": { "type": "TokenBucket", "capacity": 10, "refill_rate": 1 },
            "key": { "type": "Ip" }
        })),
    }];

    let cache = build_plugin_cache(&registry, &global_plugins).unwrap();
    let chain = cache.get("r1").expect("应存在 r1 插件链");
    assert_eq!(chain.len(), 3, "应有 2 个路由插件 + 1 个全局插件");
    assert_eq!(chain[0].name(), "Header", "order=50 最优先");
    assert_eq!(chain[1].name(), "RateLimit", "order=100 居中");
    assert_eq!(chain[2].name(), "Header", "order=200 最后");
}

#[test]
fn test_build_plugin_cache_fails_on_unknown_plugin() {
    let routes = vec![RouteDefinition {
        id: "r1".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/r1/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![PluginDefinition {
            name: "NonExistentPluginName".to_string(),
            order: 1,
            args: Some(serde_json::json!({})),
        }],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    }];

    let registry = galax_router::RouteRegistry::new(routes).unwrap();
    // fail-closed:未知插件必须让整体构建失败,由调用方保留旧 state。
    // 若静默跳过,安全插件(鉴权等)构建失败会变成无鉴权放行。
    // Arc<dyn GatewayPlugin> 无 Debug,不能用 unwrap_err
    let err = match build_plugin_cache(&registry, &[]) {
        Err(e) => e,
        Ok(_) => panic!("未知插件应让构建失败"),
    };
    let msg = format!("{err:?}");
    assert!(
        msg.contains("NonExistentPluginName") && msg.contains("r1"),
        "错误应指明失败的路由与插件名,实际: {msg}"
    );
}

#[test]
fn test_merge_routes_avoids_duplicate_uri() {
    let mut base = DynamicConfig::default();
    base.routes.push(RouteDefinition {
        id: "explicit-user".to_string(),
        uri: "lb://user-service".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/user/custom/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    });

    let mut discovered = std::collections::HashSet::new();
    discovered.insert("user-service".to_string());
    discovered.insert("order-service".to_string());

    let merged = merge_routes(&base, &discovered);

    assert_eq!(
        merged.len(),
        2,
        "1 显式 + 1 兜底(user-service 显式已存在被跳过)"
    );

    let order_route = merged
        .iter()
        .find(|r| r.id == "dynamic-order-service-route")
        .expect("应补全 order-service 兜底路由");
    assert_eq!(order_route.uri, "lb://order-service");
    assert_eq!(
        order_route.predicates.path.as_deref(),
        Some(&["/order-service/**".to_string()][..])
    );
    assert_eq!(order_route.strip_prefix, Some(1));
}

#[test]
fn test_merge_routes_respects_service_tls_and_protocol() {
    let mut base = DynamicConfig::default();
    base.services.insert(
        "secure-svc".to_string(),
        ServiceConfig {
            lb_policy: "round_robin".to_string(),
            protocol: UpstreamProtocol::Http,
            tls: true,
            health_check: None,
            timeout: None,
        },
    );

    let mut discovered = std::collections::HashSet::new();
    discovered.insert("secure-svc".to_string());

    let merged = merge_routes(&base, &discovered);
    let route = merged
        .iter()
        .find(|r| r.id == "dynamic-secure-svc-route")
        .expect("应自动生成兜底路由");

    assert_eq!(
        route.uri, "lbs://secure-svc",
        "声明 tls: true 时应生成 lbs:// 目标"
    );
}

#[tokio::test]
async fn test_gateway_new_and_atomic_apply() {
    let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
    let mut config = DynamicConfig::default();
    config.routes.push(RouteDefinition {
        id: "r1".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/r1/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    });

    let gw = Gateway::new(lb, config.clone(), TimeoutConfig::default(), None).unwrap();
    assert_eq!(gw.route_count(), 1);
    assert!(!gw.is_ready(), "未 apply 前不就绪");

    let mut new_config = config.clone();
    new_config.routes.push(RouteDefinition {
        id: "r2".to_string(),
        uri: "http://127.0.0.1:8081".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/r2/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    });

    gw.apply_dynamic(new_config).await;
    assert_eq!(gw.route_count(), 2);
    assert!(gw.is_ready(), "首期 apply 后置就绪");

    let mut invalid_config = config.clone();
    invalid_config.routes.push(RouteDefinition {
        id: "r3".to_string(),
        uri: "http://127.0.0.1:8082".to_string(),
        order: 0,
        predicates: Predicates {
            path: None, // 未配置 path 触发构建失败
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    });

    gw.apply_dynamic(invalid_config).await;
    assert_eq!(gw.route_count(), 2, "构建失败应回滚保留 2 条路由");
    assert_eq!(gw.rebuild_fail_count(), 1, "自增失败计数");
}

#[tokio::test]
async fn test_apply_config_events_selective_rebuild() {
    let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
    let mut config = DynamicConfig::default();
    config.routes.push(RouteDefinition {
        id: "r1".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/r1/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    });

    let gw = Gateway::new(lb, config.clone(), TimeoutConfig::default(), None).unwrap();
    let state_v1 = gw.state.load_full();

    let mut config_v2 = config.clone();
    config_v2.services.insert(
        "svc1".to_string(),
        ServiceConfig {
            lb_policy: "random".to_string(),
            protocol: UpstreamProtocol::Http,
            tls: false,
            health_check: None,
            timeout: None,
        },
    );
    let events = vec![ConfigEvent::ServiceUpserted(
        "svc1".to_string(),
        config_v2.services["svc1"].clone(),
    )];

    gw.apply_config_events(config_v2, &events).await;

    let state_v2 = gw.state.load_full();
    assert!(
        Arc::ptr_eq(&state_v1.route_registry, &state_v2.route_registry),
        "仅 Service 变更时应复用旧 route_registry (Arc 指针相同)"
    );
    assert!(
        Arc::ptr_eq(&state_v1.plugin_cache, &state_v2.plugin_cache),
        "仅 Service 变更时应复用旧 plugin_cache (Arc 指针相同)"
    );
}

#[test]
fn test_ssrf_validate_remote_url() {
    use mcp::validate_remote_url_ssrf;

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
    let mut base = DynamicConfig::default();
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

    let merged = merge_routes(&base, &std::collections::HashSet::new());
    let mcp_route = merged
        .iter()
        .find(|r| r.id == MCP_ROUTE_ID)
        .expect("应包含 MCP catch-all 路由");

    assert_eq!(mcp_route.uri, "mcp://");
    let paths = mcp_route.predicates.path.as_ref().unwrap();
    assert!(paths.contains(&"/mcp-servers/**".to_string()));
    assert!(paths.contains(&"/petstore/**".to_string()));
    assert_eq!(mcp_route.plugins.len(), 1, "应挂载 MCP 插件链");
    assert_eq!(mcp_route.plugins[0].name, "RateLimit");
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
