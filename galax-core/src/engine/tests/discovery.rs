use super::*;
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
