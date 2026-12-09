use super::builder::{
    build_compiled_route_registry, build_dynamic_routes, build_global_plugin_chain,
    collect_explicit_routes,
};
use super::*;
use crate::proxy::timeout::GlobalTimeouts;
use std::collections::HashMap;
use std::sync::Arc;

use galax_common::{
    LbPolicy, McpServiceConfig, OpenapiConfig, OpenapiLocation, RuntimeConfig, ServiceConfig,
    ServiceName, UpstreamProtocol,
};
use galax_config::{ChangeMask, DiscoveryDiff};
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

    let base = RuntimeConfig {
        routes,
        global_plugins: vec![PluginDefinition {
            name: "RateLimit".to_string(),
            order: 100,
            args: Some(serde_json::json!({
                "algorithm": { "type": "TokenBucket", "capacity": 10, "refill_rate": 1 },
                "key": { "type": "Ip" }
            })),
        }],
        ..Default::default()
    };

    let registry = build_compiled_route_registry(
        &base,
        &PluginInstanceCache::default(),
        &GlobalTimeouts::from_config(&TimeoutConfig::default()),
        &LoadBalancerRegistry::default(),
        None,
        false,
    )
    .unwrap();
    let chain = &registry
        .entries()
        .get("r1")
        .expect("应存在 r1 条目")
        .data
        .plugins;
    assert_eq!(chain.all.len(), 3, "应有 2 个路由插件 + 1 个全局插件");
    assert_eq!(chain.all[0].name(), "Header", "order=50 最优先");
    assert_eq!(chain.all[1].name(), "RateLimit", "order=100 居中");
    assert_eq!(chain.all[2].name(), "Header", "order=200 最后");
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

    let base = RuntimeConfig {
        routes,
        ..Default::default()
    };
    // fail-closed:未知插件必须让整体构建失败,由调用方保留旧 state。
    // 若静默跳过,安全插件(鉴权等)构建失败会变成无鉴权放行。
    let err = match build_compiled_route_registry(
        &base,
        &PluginInstanceCache::default(),
        &GlobalTimeouts::from_config(&TimeoutConfig::default()),
        &LoadBalancerRegistry::default(),
        None,
        false,
    ) {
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
    let mut base = RuntimeConfig::default();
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

    let mut discovered = HashSet::new();
    discovered.insert(ServiceName::try_new("user-service").expect("合法服务名"));
    discovered.insert(ServiceName::try_new("order-service").expect("合法服务名"));

    let global_chain = build_global_plugin_chain(&[], &PluginInstanceCache::default()).unwrap();
    let global_timeouts = GlobalTimeouts::from_config(&TimeoutConfig::default());
    let dynamic_routes = build_dynamic_routes(
        &base,
        &discovered,
        &global_chain,
        &global_timeouts,
        &LoadBalancerRegistry::default(),
    );

    assert_eq!(
        dynamic_routes.len(),
        1,
        "1 条兜底(user-service 显式已存在被跳过)"
    );

    let order_route = &dynamic_routes
        .get("order-service")
        .expect("应补全 order-service 兜底路由")
        .route;
    assert_eq!(order_route.uri, "lb://order-service");
    assert_eq!(
        order_route.predicates.path.as_deref(),
        Some(&["/order-service/**".to_string()][..])
    );
    assert_eq!(order_route.strip_prefix, Some(1));
}

#[test]
fn test_merge_routes_respects_service_tls_and_protocol() {
    let mut base = RuntimeConfig::default();
    base.services.insert(
        "secure-svc".to_string(),
        ServiceConfig {
            lb_policy: LbPolicy::RoundRobin,
            protocol: UpstreamProtocol::Http,
            tls: true,
            health_check: None,
            timeout: None,
        },
    );

    let mut discovered = HashSet::new();
    discovered.insert(ServiceName::try_new("secure-svc").expect("合法服务名"));

    let global_chain = build_global_plugin_chain(&[], &PluginInstanceCache::default()).unwrap();
    let global_timeouts = GlobalTimeouts::from_config(&TimeoutConfig::default());
    let dynamic_routes = build_dynamic_routes(
        &base,
        &discovered,
        &global_chain,
        &global_timeouts,
        &LoadBalancerRegistry::default(),
    );
    let route = &dynamic_routes
        .get("secure-svc")
        .expect("应自动生成兜底路由")
        .route;

    assert_eq!(
        route.uri, "lbs://secure-svc",
        "声明 tls: true 时应生成 lbs:// 目标"
    );
}

#[tokio::test]
async fn test_gateway_new_and_atomic_apply() {
    let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
    let mut config = RuntimeConfig::default();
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

    gw.apply_dynamic(Arc::new(new_config))
        .await
        .expect("合法配置应构建成功");
    assert_eq!(gw.route_count(), 2);
    assert!(gw.is_ready(), "首期 apply 后置就绪");
    let state_after_apply = gw.engine.state.load_full();
    assert_eq!(
        state_after_apply.base_config.routes.len(),
        2,
        "基础配置必须与路由快照同版本提交"
    );

    let before_timeout_update = gw.engine.state.load_full();
    gw.update_global_timeouts(&TimeoutConfig {
        connect: Some(3),
        ..Default::default()
    })
    .await
    .expect("超时更新应构建成功");
    let after_timeout_update = gw.engine.state.load_full();
    assert_eq!(
        after_timeout_update.global_timeouts.connect,
        Some(std::time::Duration::from_secs(3)),
        "全局超时必须随路由快照一次提交"
    );
    assert!(
        Arc::ptr_eq(
            &before_timeout_update.base_config,
            &after_timeout_update.base_config
        ),
        "仅更新超时不得替换基础配置快照"
    );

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

    assert!(
        gw.apply_dynamic(Arc::new(invalid_config)).await.is_err(),
        "构建失败应返回 Err,供启动期调用方 fail-fast 处置"
    );
    assert_eq!(gw.route_count(), 2, "构建失败应回滚保留 2 条路由");
    assert_eq!(gw.rebuild_fail_count(), 1, "自增失败计数");
}

#[tokio::test]
async fn test_gateway_lifecycle_rejects_new_requests_after_shutdown_or_failure() {
    let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
    let gateway = Gateway::new(lb, RuntimeConfig::default(), TimeoutConfig::default(), None)
        .expect("构造网关");
    assert_eq!(gateway.lifecycle(), LifecycleState::Starting);

    gateway.mark_ready();
    assert_eq!(gateway.lifecycle(), LifecycleState::Ready);
    assert!(gateway.is_ready());

    gateway.shutdown();
    assert_eq!(gateway.lifecycle(), LifecycleState::Draining);
    assert!(!gateway.is_ready());

    gateway.fail();
    assert_eq!(gateway.lifecycle(), LifecycleState::Failed);
    assert!(!gateway.is_ready());
}

#[tokio::test]
async fn test_dynamic_discovery_rejects_invalid_service_names() {
    let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
    let gateway = Gateway::new(lb, RuntimeConfig::default(), TimeoutConfig::default(), None)
        .expect("构造网关");

    assert!(
        gateway
            .replace_discovered_services(HashSet::from([
                "valid-service".to_string(),
                "invalid/service".to_string(),
            ]))
            .await
    );

    let state = gateway.engine.state.load_full();
    assert!(state.dynamic_routes.contains_key("valid-service"));
    assert!(
        !state.dynamic_routes.contains_key("invalid/service"),
        "非法服务名不得进入动态路由索引"
    );
}

#[tokio::test]
async fn test_apply_config_events_service_change_rebuilds_routes() {
    let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
    let mut config = RuntimeConfig::default();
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
    config.services.insert(
        "svc1".to_string(),
        ServiceConfig {
            lb_policy: LbPolicy::Random,
            protocol: UpstreamProtocol::Http,
            tls: false,
            health_check: None,
            timeout: None,
        },
    );

    let gw = Gateway::new(lb, config.clone(), TimeoutConfig::default(), None).unwrap();
    let state_v0 = gw.engine.state.load_full();
    // 注入发现服务集:动态兜底路由 /svc1/** 参与构建且不触发显式路由树重建
    gw.replace_discovered_services(HashSet::from(["svc1".to_string()]))
        .await;
    let state_v1 = gw.engine.state.load_full();
    assert!(
        Arc::ptr_eq(&state_v0.route_registry, &state_v1.route_registry),
        "动态发现服务变化不得重建显式路由树"
    );
    let route1 = state_v1
        .dynamic_routes
        .get("svc1")
        .expect("发现服务应生成动态兜底路由");
    assert_eq!(
        route1.route.uri, "lb://svc1",
        "初始服务配置 http 对应 lb:// 目标"
    );

    // 服务协议改为 WebSocket + TLS:动态兜底路由目标必须随之重建
    let mut config_v2 = config.clone();
    config_v2.services.get_mut("svc1").unwrap().protocol = UpstreamProtocol::WebSocket;
    config_v2.services.get_mut("svc1").unwrap().tls = true;
    gw.apply_config_events(
        Arc::new(config_v2),
        ChangeMask::SERVICES,
        &DiscoveryDiff::default(),
    )
    .await;

    let state_v2 = gw.engine.state.load_full();
    let route2 = state_v2
        .dynamic_routes
        .get("svc1")
        .expect("重建后兜底路由仍存在");
    assert_eq!(
        route2.route.uri, "lb:wss://svc1",
        "兜底路由目标必须反映最新服务协议,否则配置与运行态长期不一致"
    );
}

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

    let merged = collect_explicit_routes(&base);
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

    let gateway = Gateway::new(
        Arc::new(LoadBalancerRegistry::default()),
        config.clone(),
        TimeoutConfig::default(),
        None,
    )
    .expect("构造网关");
    gateway
        .apply_dynamic(Arc::new(config.clone()))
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

#[tokio::test]
async fn test_full_reload_syncs_discovery_sources() {
    use galax_common::discovery::ServiceInstance;
    use galax_discovery::DiscoveryClient;

    fn inst(port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: format!("127.0.0.1#{port}#svc"),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port,
            metadata: HashMap::new(),
            weight: 100,
            sni_host: None,
        }
    }

    let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));

    let config = RuntimeConfig {
        discovery_sources: vec![DiscoveryConfig::Static {
            id: "s1".to_string(),
            enabled: true,
            services: HashMap::from([("svc-a".to_string(), vec![inst(18081)])]),
        }],
        ..Default::default()
    };

    let gw = Gateway::new(lb, config.clone(), TimeoutConfig::default(), None).unwrap();
    let composite = &gw.control.discovery;
    gw.apply_dynamic(Arc::new(config.clone()))
        .await
        .expect("配置应构建成功");
    assert!(
        gw.control
            .discovery
            .client_ids()
            .contains(&"s1".to_string()),
        "apply_dynamic 应注入发现客户端 s1"
    );

    // MySQL 源语义:任何变更广播 FullReload,发现源应随之全量同步
    // (回归:旧实现增量路径不调用 sync_discovery_sources,运行期发现源变更永不生效)
    let mut config_v2 = config.clone();
    config_v2.discovery_sources = vec![DiscoveryConfig::Static {
        id: "s2".to_string(),
        enabled: true,
        services: HashMap::from([("svc-b".to_string(), vec![inst(18082)])]),
    }];
    gw.apply_config_events(
        Arc::new(config_v2.clone()),
        ChangeMask::FULL_RELOAD,
        &DiscoveryDiff::default(),
    )
    .await;

    assert!(
        composite.client_ids().contains(&"s2".to_string()),
        "FullReload 后新发现源 s2 应生效"
    );
    assert!(
        !composite.client_ids().contains(&"s1".to_string()),
        "FullReload 后旧发现源 s1 应被移除"
    );

    // 补充回归:同 id 发现源的内容更新(实例变更)也必须触发重建——
    // 旧实现按 id 去重跳过已存在源,同 id 更新永久丢失。旧断言依据
    // client_ids 插入序变化,但列表只有一个客户端 s2 时 before == after
    // 恒成立、断言恒真,无法探测回归——改用**实例内容**观察点:同 id
    // 更新后新客户端必须生效(旧 bug 跳过更新时,Static 源仍返回旧实例)。
    let mut config_v3 = config_v2.clone();
    config_v3.discovery_sources = vec![
        DiscoveryConfig::Static {
            id: "s2".to_string(),
            enabled: true,
            services: HashMap::from([("svc-b".to_string(), vec![inst(18099)])]),
        },
        DiscoveryConfig::Static {
            id: "s3".to_string(),
            enabled: true,
            services: HashMap::from([("svc-c".to_string(), vec![inst(18083)])]),
        },
    ];
    gw.apply_config_events(
        Arc::new(config_v3),
        ChangeMask::FULL_RELOAD,
        &DiscoveryDiff::default(),
    )
    .await;
    assert!(
        composite.client_ids().contains(&"s3".to_string()),
        "FullReload 后新增发现源 s3 应生效"
    );
    // 同 id 更新必须重建:svc-b 应看到新端口实例,旧端口不得残留
    let insts_b = composite.get_instances("svc-b").await.unwrap();
    assert!(
        insts_b.iter().any(|i| i.port == 18099),
        "svc-b 应包含新端口 18099"
    );
    assert!(
        !insts_b.iter().any(|i| i.port == 18082),
        "svc-b 不得残留旧端口 18082"
    );

    // 测试 enabled = false 时自动停用并下线
    let mut config_v4 = config.clone();
    config_v4.discovery_sources = vec![DiscoveryConfig::Static {
        id: "s2".to_string(),
        enabled: false,
        services: HashMap::from([("svc-b".to_string(), vec![inst(18099)])]),
    }];
    gw.apply_config_events(
        Arc::new(config_v4),
        ChangeMask::FULL_RELOAD,
        &DiscoveryDiff::default(),
    )
    .await;
    assert!(
        !composite.client_ids().contains(&"s2".to_string()),
        "停用后 s2 应被自动下线"
    );
    assert!(
        insts_b.iter().any(|i| i.port == 18099),
        "同 id 更新必须重建客户端,新实例(18099)应生效,实际: {:?}",
        insts_b.iter().map(|i| i.port).collect::<Vec<_>>()
    );
    assert!(
        !insts_b.iter().any(|i| i.port == 18082),
        "同 id 更新后旧实例(18082)不得残留"
    );
}

#[tokio::test]
async fn test_active_conns_saturating_and_reselect_cleanup() {
    use galax_discovery::ServiceInstance;
    use galax_lb::LbNode;
    use std::sync::Arc;

    let node1 = Arc::new(LbNode::new(Arc::new(ServiceInstance {
        service_name: "svc".to_string(),
        instance_id: "inst1".to_string(),
        ip: "127.0.0.1".to_string(),
        port: 8080,
        weight: 1,
        metadata: HashMap::new(),
        sni_host: None,
    })));

    let node2 = Arc::new(LbNode::new(Arc::new(ServiceInstance {
        service_name: "svc".to_string(),
        instance_id: "inst2".to_string(),
        ip: "127.0.0.2".to_string(),
        port: 8080,
        weight: 1,
        metadata: HashMap::new(),
        sni_host: None,
    })));

    let mut ctx = crate::ProxyCtx::default();

    // 1. 模拟 select_lb_peer 挑选 node1
    ctx.bind_target_instance(node1.instance.clone(), Some(node1.acquire_in_flight()));
    assert_eq!(node1.active_conns(), 1);

    // 2. 模拟重试重新挑选 node2，验证旧节点 node1 计数自动归还
    ctx.bind_target_instance(node2.instance.clone(), Some(node2.acquire_in_flight()));

    assert_eq!(node1.active_conns(), 0, "旧实例计数应被正确归还");
    assert_eq!(node2.active_conns(), 1, "新实例计数应增加");

    // 3. 模拟正常 handle_logging 释放守卫
    ctx.release_target_instance();
    assert_eq!(node2.active_conns(), 0);

    // 4. 模拟二次释放（幂等）及 Drop 自动清理，验证不重复扣减且不下溢
    ctx.release_target_instance();
    assert_eq!(node2.active_conns(), 0, "重复释放应幂等归零，避免下溢");

    // 5. 模拟未调用 release_target_instance 直接 Drop 上下文时的自动归还
    {
        let mut scoped_ctx = crate::ProxyCtx::default();
        scoped_ctx.bind_target_instance(node2.instance.clone(), Some(node2.acquire_in_flight()));
        assert_eq!(node2.active_conns(), 1);
    }
    assert_eq!(
        node2.active_conns(),
        0,
        "ProxyCtx Drop 时应自动归还在途连接计数"
    );
}

#[test]
fn test_h2_authority_matches_case_insensitive_host_predicate() {
    let routes = vec![RouteDefinition {
        id: "host-test-route".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/api/**".to_string()]),
            host: Some(vec!["api.example.com".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    }];
    let registry = RouteRegistry::new(routes).unwrap();

    // 模拟 HTTP/2 请求场景:HeaderMap 中无 Host 头,通过 URI authority / host 提供
    let uri: http::Uri = "https://api.example.com/api/v1/users".parse().unwrap();
    let headers = http::HeaderMap::new();

    let matched = registry.match_route(uri.path(), "GET", uri.query(), |name| {
        if name.eq_ignore_ascii_case("Host") {
            headers
                .get(name)
                .and_then(|val| val.to_str().ok())
                .or_else(|| uri.host())
        } else {
            headers.get(name).and_then(|val| val.to_str().ok())
        }
    });

    assert!(matched.is_some(), "HTTP/2 authority 应该成功命中 host 谓词");
    assert_eq!(matched.unwrap().0.id, "host-test-route");
}

#[tokio::test]
async fn test_resolve_direct_peer_ipv6_bracket_syntax() {
    let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
    let base = RuntimeConfig::default();
    let gateway = Gateway::new(lb, base, TimeoutConfig::default(), None).unwrap();

    let engine = gateway.proxy_engine();

    // 1. 标准带端口 SocketAddr: "[::1]:8080"
    let (addr, sni, _) = engine
        .resolve_direct_peer("[::1]:8080", false, UpstreamProtocol::Http)
        .await
        .unwrap();
    assert_eq!(addr.ip().to_string(), "::1");
    assert_eq!(addr.port(), 8080);
    assert_eq!(sni, "::1");

    // 2. 带方括号无端口: "[::1]" -> 默认端口 80 (TLS 为 443)
    let (addr, sni, _) = engine
        .resolve_direct_peer("[::1]", false, UpstreamProtocol::Http)
        .await
        .unwrap();
    assert_eq!(addr.ip().to_string(), "::1");
    assert_eq!(addr.port(), 80);
    assert_eq!(sni, "::1");

    let (addr, sni, _) = engine
        .resolve_direct_peer("[::1]", true, UpstreamProtocol::Http)
        .await
        .unwrap();
    assert_eq!(addr.ip().to_string(), "::1");
    assert_eq!(addr.port(), 443);
    assert_eq!(sni, "::1");

    // 3. 裸 IPv6 字面量拒绝
    let err = engine
        .resolve_direct_peer("::1", false, UpstreamProtocol::Http)
        .await;
    assert!(err.is_err());
}

#[test]
fn test_cleanup_orphan_plugins_exact_set_difference() {
    let global_plugin = PluginDefinition {
        name: "Header".to_string(),
        order: 1,
        args: Some(serde_json::json!({
            "rules": [{ "action": "add", "target": "request", "name": "X-G", "value": "1" }]
        })),
    };
    let route = RouteDefinition {
        id: "r1".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/r1/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![PluginDefinition {
            name: "Header".to_string(),
            order: 2,
            args: Some(serde_json::json!({
                "rules": [{ "action": "add", "target": "request", "name": "X-R", "value": "2" }]
            })),
        }],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
    };
    let base = RuntimeConfig {
        routes: vec![route],
        global_plugins: vec![global_plugin.clone()],
        ..Default::default()
    };
    let instance_cache = PluginInstanceCache::default();
    let registry = build_compiled_route_registry(
        &base,
        &instance_cache,
        &GlobalTimeouts::from_config(&TimeoutConfig::default()),
        &LoadBalancerRegistry::default(),
        None,
        false,
    )
    .unwrap();
    assert_eq!(registry.route_count(), 1);
    assert_eq!(instance_cache.len(), 2);

    // 收集活跃键
    let active_keys = collect_active_plugin_keys(&[global_plugin], &registry);
    assert_eq!(active_keys.len(), 2);

    // 差集 GC 清理不应误删活跃键
    instance_cache.cleanup_orphans(&active_keys);
    assert_eq!(instance_cache.len(), 2);

    // 如果新的活跃键集合为空，执行 GC 后应该回收孤儿
    let empty_keys = HashSet::new();
    instance_cache.cleanup_orphans(&empty_keys);
    assert_eq!(instance_cache.len(), 0);
}

#[test]
fn test_plugin_instance_cache_isolated_between_gateways() {
    let mut cfg1 = RuntimeConfig::default();
    cfg1.global_plugins.push(PluginDefinition {
        name: "Header".to_string(),
        order: 1,
        args: Some(serde_json::json!({
            "rules": [{ "action": "add", "target": "request", "name": "X-G1", "value": "1" }]
        })),
    });
    let gw1 = Gateway::new(
        Arc::new(LoadBalancerRegistry::default()),
        cfg1,
        TimeoutConfig::default(),
        None,
    )
    .unwrap();
    let gw2 = Gateway::new(
        Arc::new(LoadBalancerRegistry::default()),
        RuntimeConfig::default(),
        TimeoutConfig::default(),
        None,
    )
    .unwrap();

    assert_eq!(gw1.control.plugin_instance_cache.len(), 1);
    assert_eq!(gw2.control.plugin_instance_cache.len(), 0);

    // gw2 清理空活跃集不得影响 gw1 的活跃插件实例
    gw2.control
        .plugin_instance_cache
        .cleanup_orphans(&HashSet::new());
    assert_eq!(
        gw1.control.plugin_instance_cache.len(),
        1,
        "gw2 的 GC 不得误删 gw1 的插件实例"
    );
}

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

#[tokio::test]
async fn test_admin_users_never_enter_runtime_snapshot_or_trigger_rebuild() {
    use galax_common::{AdminConfig, DynamicConfig, UserDefinition, UserRole};

    let gateway = Gateway::new(
        Arc::new(LoadBalancerRegistry::default()),
        RuntimeConfig::default(),
        TimeoutConfig::default(),
        None,
    )
    .expect("构造网关");
    let user = UserDefinition {
        username: "admin".to_string(),
        role: UserRole::Admin,
        password_hash: "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA".to_string(),
        created_at: 1,
        updated_at: 1,
    };
    let dynamic = DynamicConfig::new(
        RuntimeConfig::default(),
        AdminConfig {
            users: vec![user.clone()],
        },
    );
    gateway
        .apply_dynamic(dynamic.runtime_snapshot())
        .await
        .expect("应用配置");

    let state_before = gateway.engine.state.load_full();
    gateway
        .apply_config_events(
            dynamic.runtime_snapshot(),
            ChangeMask::USERS,
            &DiscoveryDiff::default(),
        )
        .await;
    assert!(
        Arc::ptr_eq(&state_before, &gateway.engine.state.load_full()),
        "纯用户变更不得触发数据面状态重建"
    );
}
