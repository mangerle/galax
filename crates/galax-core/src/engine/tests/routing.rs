use super::*;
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
        retry: None,
        static_mount: None,
        grpc_web: false,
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

    let cache = PluginInstanceCache::default();
    let mut staged = PluginCacheStaged::default();
    let empty_static_sites = HashMap::new();
    let mut build_ctx = RouteBuildContext {
        instance_cache: &cache,
        staged_plugins: &mut staged,
        policy_slots: None,
        static_sites: &empty_static_sites,
        grpc_transcode: None,
    };
    let registry = build_compiled_route_registry(&base, &mut build_ctx, None, false)
        .unwrap()
        .registry;
    let chain = &registry
        .get_entry("r1")
        .expect("应存在 r1 条目")
        .payload
        .plugins;
    assert_eq!(chain.plugins().len(), 3, "应有 2 个路由插件 + 1 个全局插件");
    assert_eq!(chain.plugins()[0].name(), "Header", "order=50 最优先");
    assert_eq!(chain.plugins()[1].name(), "RateLimit", "order=100 居中");
    assert_eq!(chain.plugins()[2].name(), "Header", "order=200 最后");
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
        retry: None,
        static_mount: None,
        grpc_web: false,
    }];

    let base = RuntimeConfig {
        routes,
        ..Default::default()
    };
    // fail-closed:未知插件必须让整体构建失败,由调用方保留旧 state。
    // 若静默跳过,安全插件(鉴权等)构建失败会变成无鉴权放行。
    let cache = PluginInstanceCache::default();
    let mut staged = PluginCacheStaged::default();
    let empty_static_sites = HashMap::new();
    let mut build_ctx = RouteBuildContext {
        instance_cache: &cache,
        staged_plugins: &mut staged,
        policy_slots: None,
        static_sites: &empty_static_sites,
        grpc_transcode: None,
    };
    let err = match build_compiled_route_registry(&base, &mut build_ctx, None, false) {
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
        retry: None,
        static_mount: None,
        grpc_web: false,
    });

    let mut discovered = HashSet::new();
    discovered.insert(ServiceName::try_new("user-service").expect("合法服务名"));
    discovered.insert(ServiceName::try_new("order-service").expect("合法服务名"));

    let cache = PluginInstanceCache::default();
    let mut staged = PluginCacheStaged::default();
    let global_chain = build_global_plugin_chain(&[], &cache, &mut staged).unwrap();
    let empty_static_sites = HashMap::new();
    let mut build_ctx = RouteBuildContext {
        instance_cache: &cache,
        staged_plugins: &mut staged,
        policy_slots: None,
        static_sites: &empty_static_sites,
        grpc_transcode: None,
    };
    let route_registry = build_compiled_route_registry(&base, &mut build_ctx, None, false)
        .unwrap()
        .registry;
    let dynamic_routes = build_dynamic_routes(DynamicRoutesParams {
        route_registry: &route_registry,
        services: &base.services,
        discovered: &discovered,
        global_plugin_chain: &global_chain,
        prev_dynamic_routes: None,
        policy_slots: None,
    });

    assert_eq!(
        dynamic_routes.len(),
        1,
        "1 条兜底(user-service 显式已存在被跳过)"
    );

    let order_route = &dynamic_routes
        .get("order-service")
        .expect("应补全 order-service 兜底路由")
        .route;
    assert_eq!(order_route.uri.as_ref(), "lb://order-service");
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
            retry: None,
            upstream_tls: None,
        },
    );

    let mut discovered = HashSet::new();
    discovered.insert(ServiceName::try_new("secure-svc").expect("合法服务名"));

    let cache = PluginInstanceCache::default();
    let mut staged = PluginCacheStaged::default();
    let global_chain = build_global_plugin_chain(&[], &cache, &mut staged).unwrap();
    let empty_static_sites = HashMap::new();
    let mut build_ctx = RouteBuildContext {
        instance_cache: &cache,
        staged_plugins: &mut staged,
        policy_slots: None,
        static_sites: &empty_static_sites,
        grpc_transcode: None,
    };
    let empty_registry = build_compiled_route_registry(&base, &mut build_ctx, None, false)
        .unwrap()
        .registry;
    let dynamic_routes = build_dynamic_routes(DynamicRoutesParams {
        route_registry: &empty_registry,
        services: &base.services,
        discovered: &discovered,
        global_plugin_chain: &global_chain,
        prev_dynamic_routes: None,
        policy_slots: None,
    });
    let route = &dynamic_routes
        .get("secure-svc")
        .expect("应自动生成兜底路由")
        .route;

    assert_eq!(
        route.uri.as_ref(),
        "lbs://secure-svc",
        "声明 tls: true 时应生成 lbs:// 目标"
    );
}

#[test]
fn test_identical_route_plugins_share_layout_but_isolate_instances() {
    let plugin = PluginDefinition {
        name: "Header".to_string(),
        order: 1,
        args: Some(serde_json::json!({
            "rules": [{ "action": "add", "target": "request", "name": "X-Test", "value": "1" }]
        })),
    };
    let mut route_a = RouteDefinition::new("route-a", "lb://svc-a");
    route_a.predicates.path = Some(vec!["/a/**".to_string()]);
    route_a.plugins.push(plugin.clone());
    let mut route_b = RouteDefinition::new("route-b", "lb://svc-b");
    route_b.predicates.path = Some(vec!["/b/**".to_string()]);
    route_b.plugins.push(plugin);
    let config = RuntimeConfig {
        routes: vec![route_a, route_b],
        ..Default::default()
    };

    let cache = PluginInstanceCache::default();
    let mut staged = PluginCacheStaged::default();
    let empty_static_sites = HashMap::new();
    let mut build_ctx = RouteBuildContext {
        instance_cache: &cache,
        staged_plugins: &mut staged,
        policy_slots: None,
        static_sites: &empty_static_sites,
        grpc_transcode: None,
    };
    let registry = build_compiled_route_registry(&config, &mut build_ctx, None, false)
        .expect("同配置双路由应构建成功")
        .registry;
    let pipeline_a = &registry
        .get_entry("route-a")
        .expect("路由 A 存在")
        .payload
        .plugins;
    let pipeline_b = &registry
        .get_entry("route-b")
        .expect("路由 B 存在")
        .payload
        .plugins;

    assert!(
        Arc::ptr_eq(
            pipeline_a.plugin_names_header(),
            pipeline_b.plugin_names_header()
        ),
        "相同插件配置组合应共享插件流水线布局骨架与名称摘要"
    );
    assert!(
        !Arc::ptr_eq(&pipeline_a.plugins()[0], &pipeline_b.plugins()[0]),
        "路由级插件实例必须保持按路由作用域隔离，不得因布局共享而复用同一运行实例"
    );
}
