use super::*;
#[tokio::test]
async fn test_route_metrics_evicted_when_route_removed_by_generation() {
    let make_route = |id: &str, path: &str| RouteDefinition {
        id: id.to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec![path.to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    };
    let mut config = RuntimeConfig::default();
    config.routes.push(make_route("r1", "/r1/**"));
    config.routes.push(make_route("r2", "/r2/**"));
    let gw = Gateway::new(config.clone(), TimeoutConfig::default(), None).unwrap();
    let state = gw.engine.state.load_full();
    for id in ["r1", "r2"] {
        let entry = state
            .route_registry()
            .get_entry(id)
            .expect("应存在测试路由");
        entry
            .payload
            .metrics
            .record_request(&gw.engine.resources.metrics, id, "GET", 200);
    }
    assert_eq!(
        gw.engine.resources.metrics.route_metric_entry_count(),
        2,
        "两条路由命中后应登记两条路由指标条目"
    );

    let mut updated = config.clone();
    updated.routes.retain(|route| route.id == "r1");
    gw.apply_dynamic(Arc::new(updated), 1)
        .await
        .expect("移除 r2 的配置应应用成功");
    assert_eq!(
        gw.engine.resources.metrics.route_metric_entry_count(),
        1,
        "代际提交后已删除路由的指标条目必须被淘汰"
    );
}

#[tokio::test]
async fn test_gateway_new_and_atomic_apply() {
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
        retry: None,
        static_mount: None,
        grpc_web: false,
    });

    let gw = Gateway::new(config.clone(), TimeoutConfig::default(), None).unwrap();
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
        retry: None,
        static_mount: None,
        grpc_web: false,
    });

    gw.apply_dynamic(Arc::new(new_config), 0)
        .await
        .expect("合法配置应构建成功");
    assert_eq!(gw.route_count(), 2);
    assert!(gw.is_ready(), "首期 apply 后置就绪");
    let state_after_apply = gw.engine.state.load_full();
    assert_eq!(
        state_after_apply.route_registry().route_count(),
        2,
        "显式路由快照必须同步提交"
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
        after_timeout_update.global_timeouts().connect,
        Some(std::time::Duration::from_secs(3)),
        "全局超时必须随路由快照一次提交"
    );
    assert!(
        Arc::ptr_eq(
            before_timeout_update.control_meta(),
            after_timeout_update.control_meta()
        ),
        "仅更新超时不得替换控制面元信息快照"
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
        retry: None,
        static_mount: None,
        grpc_web: false,
    });

    assert!(
        gw.apply_dynamic(Arc::new(invalid_config), 0).await.is_err(),
        "构建失败应返回 Err,供启动期调用方 fail-fast 处置"
    );
    assert_eq!(gw.route_count(), 2, "构建失败应回滚保留 2 条路由");
    assert_eq!(gw.rebuild_fail_count(), 1, "自增失败计数");
}

#[tokio::test]
async fn test_gateway_lifecycle_rejects_new_requests_after_shutdown_or_failure() {
    let gateway =
        Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None).expect("构造网关");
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
    let gateway =
        Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None).expect("构造网关");

    assert!(
        gateway
            .replace_discovered_services(HashSet::from([
                "valid-service".to_string(),
                "invalid/service".to_string(),
            ]))
            .await
    );

    let state = gateway.engine.state.load_full();
    assert!(state.dynamic_routes().contains_key("valid-service"));
    assert!(
        !state.dynamic_routes().contains_key("invalid/service"),
        "非法服务名不得进入动态路由索引"
    );
}

#[tokio::test]
async fn test_apply_config_events_service_change_rebuilds_routes() {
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
        retry: None,
        static_mount: None,
        grpc_web: false,
    });
    config.services.insert(
        "svc1".to_string(),
        ServiceConfig {
            lb_policy: LbPolicy::Random,
            protocol: UpstreamProtocol::Http,
            tls: false,
            health_check: None,
            timeout: None,
            retry: None,
            upstream_tls: None,
        },
    );

    let gw = Gateway::new(config.clone(), TimeoutConfig::default(), None).unwrap();
    let state_v0 = gw.engine.state.load_full();
    // 注入发现服务集:动态兜底路由 /svc1/** 参与构建且不触发显式路由树重建
    gw.replace_discovered_services(HashSet::from(["svc1".to_string()]))
        .await;
    let state_v1 = gw.engine.state.load_full();
    assert!(
        Arc::ptr_eq(state_v0.route_registry(), state_v1.route_registry()),
        "动态发现服务变化不得重建显式路由树"
    );
    let route1 = state_v1
        .dynamic_routes()
        .get("svc1")
        .expect("发现服务应生成动态兜底路由");
    assert_eq!(
        route1.route.uri.as_ref(),
        "lb://svc1",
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
        0,
    )
    .await;

    let state_v2 = gw.engine.state.load_full();
    let route2 = state_v2
        .dynamic_routes()
        .get("svc1")
        .expect("重建后兜底路由仍存在");
    assert_eq!(
        route2.route.uri.as_ref(),
        "lb:wss://svc1",
        "兜底路由目标必须反映最新服务协议,否则配置与运行态长期不一致"
    );
}

#[tokio::test]
async fn test_apply_config_events_service_timeout_rebuilds_explicit_route_policy() {
    let mut config = RuntimeConfig::default();
    config.routes.push(RouteDefinition {
        id: "r1".to_string(),
        uri: "lb://svc1".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/r1/**".to_string()]),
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
    config.services.insert(
        "svc1".to_string(),
        ServiceConfig {
            lb_policy: LbPolicy::RoundRobin,
            protocol: UpstreamProtocol::Http,
            tls: false,
            health_check: None,
            timeout: Some(TimeoutConfig {
                connect: Some(1),
                read: Some(2),
                ..Default::default()
            }),
            retry: None,
            upstream_tls: None,
        },
    );

    let gw = Gateway::new(config.clone(), TimeoutConfig::default(), None).unwrap();
    let before = gw.engine.state.load_full();
    assert_eq!(
        before
            .service_policy_by_name("svc1")
            .expect("svc1 策略必须存在")
            .peer_policies
            .http
            .read_timeout,
        std::time::Duration::from_secs(2)
    );

    let mut config_v2 = config;
    config_v2
        .services
        .get_mut("svc1")
        .expect("测试服务必须存在")
        .timeout = Some(TimeoutConfig {
        connect: Some(3),
        read: Some(7),
        ..Default::default()
    });
    gw.apply_config_events(
        Arc::new(config_v2),
        ChangeMask::SERVICES,
        &DiscoveryDiff::default(),
        0,
    )
    .await;

    let after = gw.engine.state.load_full();
    assert!(
        Arc::ptr_eq(before.route_registry(), after.route_registry()),
        "仅变更服务级超时时，显式路由注册表指针必须保持不变（零重建）"
    );
    assert_eq!(
        after
            .service_policy_by_name("svc1")
            .expect("svc1 策略必须存在")
            .peer_policies
            .http
            .read_timeout,
        std::time::Duration::from_secs(7),
        "服务级超时变化后，服务运行时 Peer 策略必须立即更新"
    );
}

#[tokio::test]
async fn test_stale_config_local_revision_does_not_overwrite_newer_runtime_state() {
    let mut config = RuntimeConfig::default();
    config.routes.push(RouteDefinition {
        id: "new-route".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/new/**".to_string()]),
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
    let gw = Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None).unwrap();
    gw.apply_dynamic(Arc::new(config), 10)
        .await
        .expect("新版本配置应应用成功");
    assert_eq!(gw.applied_local_revision(), 10);
    assert_eq!(gw.route_count(), 1);

    let mut stale = RuntimeConfig::default();
    stale.routes.push(RouteDefinition {
        id: "stale-route".to_string(),
        uri: "http://127.0.0.1:8081".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/stale/**".to_string()]),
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
    gw.apply_config_events(
        Arc::new(stale),
        ChangeMask::FULL_RELOAD,
        &DiscoveryDiff::default(),
        9,
    )
    .await;

    assert_eq!(gw.applied_local_revision(), 10);
    assert_eq!(gw.route_count(), 1);
    let state = gw.engine.state.load_full();
    assert!(
        state.route_registry().contains_route("new-route"),
        "晚到的旧配置不得覆盖已应用的新配置"
    );
    assert!(!state.route_registry().contains_route("stale-route"));
}

#[test]
fn gateway_owns_lb_registry_and_injects_composite_discovery_client() {
    use galax_discovery::DiscoveryQuery;

    let gateway =
        Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None).expect("构造网关");
    let lb_registry = gateway.lb_registry();
    assert_eq!(
        lb_registry
            .discovery_client()
            .map(|client| client.client_id().to_string())
            .as_deref(),
        Some("composite"),
        "Gateway 必须独占创建 LB 注册表并注入 Composite 发现客户端"
    );
    assert_eq!(gateway.discovery_client().client_id(), "composite");
}

#[tokio::test]
async fn test_update_global_timeouts_keeps_route_registry_unchanged() {
    let mut config = RuntimeConfig::default();
    config.routes.push(RouteDefinition::new(
        "r1".to_string(),
        "http://127.0.0.1:8080".to_string(),
    ));
    config.services.insert(
        "svc1".to_string(),
        ServiceConfig {
            lb_policy: LbPolicy::RoundRobin,
            protocol: UpstreamProtocol::Http,
            tls: false,
            health_check: None,
            timeout: None,
            retry: None,
            upstream_tls: None,
        },
    );
    let gw = Gateway::new(config, TimeoutConfig::default(), None).unwrap();
    let before = gw.engine.state.load_full();
    assert_eq!(
        before.default_peer_policies().http.read_timeout,
        std::time::Duration::from_secs(30)
    );

    let updated = TimeoutConfig {
        read: Some(12),
        ..Default::default()
    };
    gw.update_global_timeouts(&updated)
        .await
        .expect("全局超时热更新应成功");

    let after = gw.engine.state.load_full();
    assert!(
        Arc::ptr_eq(before.route_registry(), after.route_registry()),
        "全局超时更新不得重建显式路由注册表"
    );
    assert!(
        Arc::ptr_eq(before.dynamic_routes(), after.dynamic_routes()),
        "全局超时更新不得重建动态路由映射"
    );
    assert_eq!(
        after.default_peer_policies().http.read_timeout,
        std::time::Duration::from_secs(12)
    );
    assert_eq!(
        after
            .service_policy_by_name("svc1")
            .expect("svc1 策略必须存在")
            .peer_policies
            .http
            .read_timeout,
        std::time::Duration::from_secs(12)
    );
}

#[test]
fn test_incremental_route_registry_reuses_arc_when_routes_unchanged() {
    let mut r1 = RouteDefinition::new("r1".to_string(), "http://127.0.0.1:8080".to_string());
    r1.predicates.path = Some(vec!["/api/v1/**".to_string()]);
    let config = RuntimeConfig {
        routes: vec![r1],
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
    let reg1 = build_compiled_route_registry(&config, &mut build_ctx, None, false)
        .unwrap()
        .registry;
    let reg2 = build_compiled_route_registry(&config, &mut build_ctx, Some(&reg1), true)
        .unwrap()
        .registry;
    assert!(
        Arc::ptr_eq(&reg1, &reg2),
        "显式路由未变更时，增量编译应零拷贝直接复用旧注册表 Arc"
    );
}

#[tokio::test]
async fn test_failed_compile_does_not_pollute_policy_slots_or_plugin_cache() {
    let mut initial = RuntimeConfig::default();
    initial.routes.push(RouteDefinition {
        id: "r-keep".to_string(),
        uri: "lb://svc-a".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/a/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![PluginDefinition {
            name: "RateLimit".to_string(),
            order: 1,
            args: Some(serde_json::json!({
                "algorithm": { "type": "TokenBucket", "capacity": 10, "refill_rate": 1 }
            })),
        }],
        strip_prefix: None,
        strip_index: None,
        timeout: Some(TimeoutConfig {
            connect: Some(1500),
            read: Some(2500),
            ..Default::default()
        }),
        static_mount: None,
        retry: None,
        grpc_web: false,
    });
    let gw = Gateway::new(initial, TimeoutConfig::default(), None).unwrap();
    let before = gw.engine.state.load_full();
    let before_slot = before
        .route_registry()
        .get_entry("r-keep")
        .unwrap()
        .payload
        .timeout_slot
        .expect("初始路由应分配超时槽位");
    let before_read = before
        .route_timeout_policy_by_slot(before_slot)
        .unwrap()
        .http
        .read_timeout;
    let before_cache_len = before.runtime().plugin_instance_cache.len();

    // 构造一个会修改 r-keep 超时与插件、但第二条路由插件非法导致编译失败的配置
    let mut broken = RuntimeConfig::default();
    broken.routes.push(RouteDefinition {
        id: "r-keep".to_string(),
        uri: "lb://svc-a".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/a/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![PluginDefinition {
            name: "RateLimit".to_string(),
            order: 1,
            args: Some(serde_json::json!({
                "algorithm": { "type": "TokenBucket", "capacity": 99, "refill_rate": 9 }
            })),
        }],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    });
    broken.routes.push(RouteDefinition {
        id: "r-broken".to_string(),
        uri: "http://127.0.0.1:8080".to_string(),
        order: 1,
        predicates: Predicates {
            path: Some(vec!["/broken/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![PluginDefinition {
            name: "NoSuchPlugin".to_string(),
            order: 1,
            args: None,
        }],
        strip_prefix: None,
        strip_index: None,
        timeout: None,
        retry: None,
        static_mount: None,
        grpc_web: false,
    });
    assert!(
        gw.apply_dynamic(Arc::new(broken), 1).await.is_err(),
        "非法插件必须导致全量编译失败"
    );

    // 触发一次仅更新全局超时的操作，验证旧代际路由超时槽位未被失败编译清空或污染
    gw.update_global_timeouts(&TimeoutConfig {
        read: Some(9000),
        ..Default::default()
    })
    .await
    .unwrap();
    let after = gw.engine.state.load_full();
    assert_eq!(
        after
            .route_timeout_policy_by_slot(before_slot)
            .unwrap()
            .http
            .read_timeout,
        before_read,
        "编译失败后不得清空或污染旧路由的自定义超时槽位"
    );
    assert_eq!(
        after.runtime().plugin_instance_cache.len(),
        before_cache_len,
        "编译失败后不得向共享插件缓存写入未提交的派生实例"
    );
}

#[test]
fn test_policy_slot_table_compacts_when_empty_ratio_exceeds_threshold() {
    let mut table = PolicySlotTable::default();
    let tc = TimeoutConfig {
        read: Some(1234),
        ..Default::default()
    };
    for idx in 0..1100 {
        let id: Arc<str> = Arc::from(format!("r-{idx}"));
        table.register_route_timeout(&id, None, &tc);
    }
    assert!(!table.should_compact(), "无空洞时不应触发压缩");
    for idx in 0..600 {
        table.clear_route_timeout(&format!("r-{idx}"));
    }
    assert!(
        table.should_compact(),
        "空洞超过 50% 且总数 > 1024 时应触发压缩"
    );
}

#[tokio::test]
async fn test_route_timeout_premerged_slot_updates_with_service_without_rebuilding_routes() {
    let mut config = RuntimeConfig::default();
    config.routes.push(RouteDefinition {
        id: "r-custom-timeout".to_string(),
        uri: "lb://svc1".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/custom/**".to_string()]),
            ..Default::default()
        },
        plugins: vec![],
        strip_prefix: None,
        strip_index: None,
        timeout: Some(TimeoutConfig {
            connect: Some(2),
            read: None,
            ..Default::default()
        }),
        static_mount: None,
        retry: None,
        grpc_web: false,
    });
    config.services.insert(
        "svc1".to_string(),
        ServiceConfig {
            lb_policy: LbPolicy::RoundRobin,
            protocol: UpstreamProtocol::Http,
            tls: false,
            health_check: None,
            timeout: Some(TimeoutConfig {
                read: Some(8),
                ..Default::default()
            }),
            retry: None,
            upstream_tls: None,
        },
    );

    let gw = Gateway::new(config.clone(), TimeoutConfig::default(), None).unwrap();
    let before = gw.engine.state.load_full();
    let entry = before
        .route_registry()
        .get_entry("r-custom-timeout")
        .expect("路由必须存在");
    let timeout_slot = entry.payload.timeout_slot.expect("应分配预合并超时槽位");
    assert!(entry.payload.service_slot().is_some(), "应分配服务槽位");
    let pre = before
        .route_timeout_policy_by_slot(timeout_slot)
        .expect("预合并超时槽位必须可 O(1) 读取");
    assert_eq!(
        pre.http.connection_timeout,
        std::time::Duration::from_secs(2)
    );
    assert_eq!(pre.http.read_timeout, std::time::Duration::from_secs(8));

    // 修改服务 read 超时：显式路由树零重建，但预合并路由超时槽位必须同步反映服务级新超时
    let mut config_v2 = config;
    config_v2.services.get_mut("svc1").unwrap().timeout = Some(TimeoutConfig {
        read: Some(15),
        ..Default::default()
    });
    gw.apply_config_events(
        Arc::new(config_v2),
        ChangeMask::SERVICES,
        &DiscoveryDiff::default(),
        0,
    )
    .await;

    let after = gw.engine.state.load_full();
    assert!(Arc::ptr_eq(before.route_registry(), after.route_registry()));
    let updated = after
        .route_timeout_policy_by_slot(timeout_slot)
        .expect("更新后预合并槽位必须同步刷新");
    assert_eq!(
        updated.http.connection_timeout,
        std::time::Duration::from_secs(2)
    );
    assert_eq!(
        updated.http.read_timeout,
        std::time::Duration::from_secs(15)
    );
}

#[tokio::test]
async fn test_lb_binding_cell_refreshes_and_seeds_from_ready_registry() {
    use galax_discovery::ServiceInstance;

    let instance = ServiceInstance {
        instance_id: "127.0.0.1#18080#svc1".to_string(),
        service_name: "svc1".to_string(),
        ip: "127.0.0.1".to_string(),
        port: 18080,
        metadata: HashMap::new(),
        weight: 100,
        sni_host: None,
    };
    let mut config = RuntimeConfig::default();
    config.routes.push(RouteDefinition {
        id: "r-lb".to_string(),
        uri: "lb://svc1".to_string(),
        order: 0,
        predicates: Predicates {
            path: Some(vec!["/lb/**".to_string()]),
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
    config.services.insert(
        "svc1".to_string(),
        ServiceConfig {
            lb_policy: LbPolicy::RoundRobin,
            protocol: UpstreamProtocol::Http,
            tls: false,
            health_check: None,
            timeout: None,
            retry: None,
            upstream_tls: None,
        },
    );
    config.discovery_sources = vec![DiscoveryConfig::Static {
        id: "static-lb".to_string(),
        enabled: true,
        services: HashMap::from([("svc1".to_string(), vec![instance])]),
    }];

    let gw = Gateway::new(config.clone(), TimeoutConfig::default(), None).unwrap();
    gw.apply_dynamic(Arc::new(config), 0).await.unwrap();
    let first = gw.engine.state.load_full();
    let slot = first
        .route_registry()
        .get_entry("r-lb")
        .and_then(|entry| entry.payload.service_slot())
        .expect("LB 路由应分配服务槽位");
    let first_binding = &first
        .service_policy_by_slot(slot)
        .expect("服务策略槽位应存在")
        .lb;
    assert!(
        first_binding.prebound().is_none(),
        "初始代际构建时 LB 尚未懒加载"
    );

    let lb = gw
        .lb_registry()
        .get_or_create_load_balancer("svc1")
        .await
        .expect("静态发现源应可创建 LB");
    first_binding.bind(lb.clone());
    assert!(
        Arc::ptr_eq(first_binding.prebound().expect("绑定写回后应可读取"), &lb),
        "首次懒加载写回后当前代际应直接命中预绑定 LB"
    );

    let refreshed = first
        .policy_slots()
        .refresh_service_policy_bindings(first.service_policies(), &gw.lb_registry());
    let refreshed_binding = &refreshed[slot.index()].lb;
    assert!(
        !Arc::ptr_eq(&first_binding.lb, &refreshed_binding.lb),
        "新代际必须创建独立绑定单元，避免继承已回收 LB 的陈旧引用"
    );
    assert!(
        Arc::ptr_eq(
            refreshed_binding
                .prebound()
                .expect("新代际应从注册表播种 LB"),
            &lb
        ),
        "刷新绑定单元时应从注册表就绪缓存播种当前 LB"
    );

    gw.update_global_timeouts(&TimeoutConfig {
        connect: Some(3),
        ..Default::default()
    })
    .await
    .unwrap();
    let next = gw.engine.state.load_full();
    let next_binding = &next
        .service_policy_by_slot(slot)
        .expect("新代际服务策略槽位应存在")
        .lb;
    assert!(
        Arc::ptr_eq(next_binding.prebound().expect("超时更新代际应播种 LB"), &lb),
        "代际重建后预绑定 LB 必须保留"
    );
}
