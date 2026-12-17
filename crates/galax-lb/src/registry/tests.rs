use super::*;
use galax_discovery::{
    CompositeDiscoveryClient, DiscoveryError, DiscoveryQuery, DiscoveryResult, InstanceSnapshot,
};
use parking_lot::Mutex as ParkingMutex;
use std::collections::HashMap as StdHashMap;
use tokio::sync::watch;

fn svc_inst(id: &str) -> galax_discovery::ServiceInstance {
    galax_discovery::ServiceInstance {
        instance_id: id.to_string(),
        service_name: "X".to_string(),
        ip: "127.0.0.1".to_string(),
        port: 8080,
        weight: 100,
        metadata: StdHashMap::new(),
        sni_host: None,
    }
}

/// 首次 get_instances 失败、之后成功的 mock:模拟发现源瞬时不可达后恢复。
/// 手动展开 #[async_trait] 的盒装 Future 签名(galax-lb 未依赖 async-trait 宏)。
struct FlakyDiscoveryClient {
    attempts: std::sync::atomic::AtomicUsize,
    instances: Vec<galax_discovery::ServiceInstance>,
    watch_tx: ParkingMutex<Option<watch::Sender<InstanceSnapshot>>>,
}

impl DiscoveryQuery for FlakyDiscoveryClient {
    fn client_name(&self) -> &str {
        "Flaky"
    }

    fn client_id(&self) -> &str {
        "flaky"
    }

    fn get_instances<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _service_name: &'life1 str,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = DiscoveryResult<Vec<galax_discovery::ServiceInstance>>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                == 0
            {
                return Err(DiscoveryError::from_anyhow(
                    "flaky",
                    "获取实例",
                    anyhow::anyhow!("Nacos 暂不可达"),
                ));
            }
            Ok(self.instances.clone())
        })
    }

    fn get_services<'life0, 'async_trait>(
        &'life0 self,
    ) -> std::pin::Pin<Box<dyn Future<Output = DiscoveryResult<Vec<String>>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { Ok(vec![]) })
    }
}

impl DiscoveryClient for FlakyDiscoveryClient {
    fn watch_service<'life0, 'life1, 'async_trait>(
        &'life0 self,
        service_name: &'life1 str,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = DiscoveryResult<watch::Receiver<InstanceSnapshot>>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let instances = self.get_instances(service_name).await?;
            let snapshot: InstanceSnapshot = instances
                .into_iter()
                .map(std::sync::Arc::new)
                .collect::<Vec<_>>()
                .into();
            let (watch_tx, watch_rx) = watch::channel(snapshot);
            *self.watch_tx.lock() = Some(watch_tx);
            Ok(watch_rx)
        })
    }
}

#[tokio::test]
async fn test_watch_task_handle_drop_aborts_background_task() {
    let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let started_flag = started.clone();
    let dropped_flag = dropped.clone();
    let handle = LbWatchTaskHandle::new(tokio::spawn(async move {
        struct DropMarker(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropMarker {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let _marker = DropMarker(dropped_flag);
        started_flag.store(true, std::sync::atomic::Ordering::Release);
        std::future::pending::<()>().await;
    }));

    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !started.load(std::sync::atomic::Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("后台任务应已启动");

    drop(handle);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !dropped.load(std::sync::atomic::Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("句柄析构应中止并释放后台 watch 任务");
}

#[test]
fn test_watch_gauge_guard_removes_label_series() {
    let metrics = Arc::new(LoadBalancerMetrics::new().expect("测试指标定义应合法"));
    let inner = Arc::new(LoadBalancerRegistryInner::new());
    let has_series = |current: &LoadBalancerMetrics| {
        current.gather().iter().any(|family| {
            family.get_name() == "galax_lb_instance_watch_connected"
                && family.get_metric().iter().any(|metric| {
                    metric
                        .get_label()
                        .iter()
                        .any(|label| label.get_name() == "service" && label.get_value() == "svc")
                })
        })
    };
    let old_generation = inner.begin_watch("svc");
    metrics.watch_connected.with_label_values(&["svc"]).set(1);
    let new_generation = inner.begin_watch("svc");

    drop(WatchGaugeGuard {
        service: "svc".to_string(),
        metrics: metrics.clone(),
        registry: inner.clone(),
        generation: old_generation,
    });
    assert!(
        has_series(&metrics),
        "旧代际任务退出不得误删新代际任务已发布的指标标签"
    );

    drop(WatchGaugeGuard {
        service: "svc".to_string(),
        metrics: metrics.clone(),
        registry: inner.clone(),
        generation: new_generation,
    });
    assert!(
        !has_series(&metrics),
        "当前代际 watch 任务退出后必须移除对应服务标签序列，避免标签基数泄漏"
    );
}

#[tokio::test]
async fn test_subscription_channel_close_invalidates_cell_and_next_request_recreates_lb() {
    let flaky = Arc::new(FlakyDiscoveryClient {
        attempts: std::sync::atomic::AtomicUsize::new(1),
        instances: vec![svc_inst("1")],
        watch_tx: ParkingMutex::new(None),
    });
    let reg = LoadBalancerRegistry::new(StdHashMap::new());
    reg.set_discovery_client(flaky.clone() as Arc<dyn DiscoveryClient>);
    let lb1 = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("首次懒加载应成功");
    assert!(!lb1.is_watch_closed());
    assert!(reg.get_ready("X").is_some_and(|lb| Arc::ptr_eq(&lb, &lb1)));

    // 释放发现层订阅发送端，模拟订阅通道进入终态
    *flaky.watch_tx.lock() = None;
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !lb1.is_watch_closed() || !reg.inner.cells.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("订阅通道关闭后 watch 任务应标记终止并回收注册表 cell");

    assert!(
        reg.get_ready("X").is_none(),
        "终止订阅的负载均衡器不得继续从 ready_cache 返回"
    );
    assert!(
        reg.active_balancers().is_empty(),
        "终止订阅的负载均衡器不得出现在活跃快照中"
    );

    let lb2 = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("下一次请求应重新懒加载成功");
    assert!(!Arc::ptr_eq(&lb1, &lb2), "应创建新的负载均衡器实例");
    assert!(!lb2.is_watch_closed());
    assert!(
        reg.get_ready("X").is_some_and(|lb| Arc::ptr_eq(&lb, &lb2)),
        "重建后的负载均衡器应重新进入 ready_cache"
    );
}

#[tokio::test]
async fn test_lazy_load_failure_not_cached_then_recovers() {
    // 回归:首次构建失败(首拉全源失败)必须返回 Err 且不缓存,
    // 下次请求重新走懒加载直到成功,不得把失败结果固化进 OnceCell。
    let flaky = Arc::new(FlakyDiscoveryClient {
        attempts: std::sync::atomic::AtomicUsize::new(0),
        instances: vec![svc_inst("1")],
        watch_tx: ParkingMutex::new(None),
    }) as Arc<dyn DiscoveryClient>;
    let composite: Arc<dyn DiscoveryClient> = Arc::new(CompositeDiscoveryClient::new(vec![flaky]));
    let reg = LoadBalancerRegistry::new(StdHashMap::new());
    reg.set_discovery_client(composite);

    let first = reg.get_or_create_load_balancer("X").await;
    assert!(
        first.is_err(),
        "全部源首拉失败时必须返回 Err,不得缓存空列表"
    );

    let second = reg.get_or_create_load_balancer("X").await;
    assert!(second.is_ok(), "失败不缓存,下个请求必须重试成功");
}

/// 构造一个空服务的最小 DiscoveryClient,用于测试 apply_policies 顺序
fn empty_discovery() -> Arc<dyn DiscoveryClient> {
    Arc::new(galax_discovery::StaticDiscoveryClient::new(
        "test-static".to_string(),
        StdHashMap::new(),
    ))
}

#[tokio::test]
async fn test_apply_policies_changed_strategy_updates_in_place() {
    let mut init_p = StdHashMap::new();
    init_p.insert("X".to_string(), LbPolicy::RoundRobin);
    let reg = LoadBalancerRegistry::new(init_p);
    reg.set_discovery_client(empty_discovery());

    let lb1 = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("create ok");
    assert_eq!(lb1.policy(), LbPolicy::RoundRobin);

    let mut new_p = StdHashMap::new();
    new_p.insert("X".to_string(), LbPolicy::Random);
    reg.apply_policies(new_p);

    let lb2 = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("recreate ok");
    assert!(
        Arc::ptr_eq(&lb1, &lb2),
        "原位热更新不应驱逐 LB 实例，新旧 Arc 应指向同一实例"
    );
    assert_eq!(lb2.policy(), LbPolicy::Random, "策略必须原位生效为 Random");
}

#[tokio::test]
async fn test_apply_policies_unchanged_strategy_keeps_instance() {
    let mut init_p = StdHashMap::new();
    init_p.insert("Y".to_string(), LbPolicy::RoundRobin);
    let reg = LoadBalancerRegistry::new(init_p);
    reg.set_discovery_client(empty_discovery());
    let lb1 = reg
        .get_or_create_load_balancer("Y")
        .await
        .expect("create ok");

    let mut same = StdHashMap::new();
    same.insert("Y".to_string(), LbPolicy::RoundRobin);
    reg.apply_policies(same);

    let lb2 = reg
        .get_or_create_load_balancer("Y")
        .await
        .expect("recreate ok");
    assert!(Arc::ptr_eq(&lb1, &lb2));
    assert_eq!(lb2.policy(), LbPolicy::RoundRobin);
}

#[tokio::test]
async fn test_apply_policies_removed_service_falls_back_to_default_in_place() {
    let mut init_p = StdHashMap::new();
    init_p.insert("X".to_string(), LbPolicy::Random);
    let reg = LoadBalancerRegistry::new(init_p);
    reg.set_discovery_client(empty_discovery());
    let lb1 = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("create ok");
    assert_eq!(lb1.policy(), LbPolicy::Random);

    reg.apply_policies(StdHashMap::new());

    let lb2 = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("recreate ok");
    assert!(Arc::ptr_eq(&lb1, &lb2));
    assert_eq!(
        lb2.policy(),
        LbPolicy::RoundRobin,
        "服务从策略表移除后应原位回落为默认策略 RoundRobin"
    );
}

#[tokio::test]
async fn test_apply_policies_new_service_updates_previous_default_in_place() {
    let reg = LoadBalancerRegistry::new(StdHashMap::new());
    reg.set_discovery_client(empty_discovery());
    let lb1 = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("create ok");
    assert_eq!(lb1.policy(), LbPolicy::RoundRobin);

    let mut new_p = StdHashMap::new();
    new_p.insert("X".to_string(), LbPolicy::Random);
    reg.apply_policies(new_p);

    let lb2 = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("recreate ok");
    assert!(Arc::ptr_eq(&lb1, &lb2));
    assert_eq!(
        lb2.policy(),
        LbPolicy::Random,
        "新增显式策略必须原位覆盖已按默认策略懒加载的 LB"
    );
}

#[tokio::test]
async fn test_passive_refresh_sweep_flushes_dirty_lb_independently() {
    let mut instances = StdHashMap::new();
    instances.insert("X".to_string(), vec![svc_inst("1"), svc_inst("2")]);
    let reg = LoadBalancerRegistry::new(StdHashMap::new());
    reg.set_discovery_client(Arc::new(galax_discovery::StaticDiscoveryClient::new(
        "test-static".to_string(),
        instances,
    )));

    let lb = reg
        .get_or_create_load_balancer("X")
        .await
        .expect("create ok");
    assert_eq!(lb.healthy_instances().len(), 2);

    // 连续失败达到默认摘除阈值（5 次）后只置位脏标记，等待独立刷新任务消费。
    for _ in 0..5 {
        lb.record_passive_outcome("1", false);
    }
    assert_eq!(
        lb.healthy_instances().len(),
        2,
        "请求热路径记录失败只置脏，不得同步重编健康快照"
    );

    reg.run_all_health_checks().await;
    assert_eq!(
        lb.healthy_instances().len(),
        2,
        "主动健康检查遍历不得消费请求热路径置位的被动脏标记"
    );

    reg.flush_all_passive_refreshes().await;
    let healthy = lb.healthy_instances();
    assert_eq!(healthy.len(), 1, "独立被动刷新应消费脏标记并摘除失败实例");
    assert_eq!(healthy[0].instance_id, "2");
}
