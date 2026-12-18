use super::*;
use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::{DiscoveryError, DiscoveryResult as Result, ServiceInstance};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::watch;

struct MockDiscoveryClient {
    id: String,
    name: String,
    instances: Result<Vec<ServiceInstance>>,
    supported: Option<String>,
    disposed: Arc<AtomicBool>,
    watched_services: Arc<Mutex<Vec<String>>>,
}

impl MockDiscoveryClient {
    fn new_arc(id: &str, name: &str, instances: Vec<ServiceInstance>) -> Arc<dyn DiscoveryClient> {
        Arc::new(Self {
            id: id.to_string(),
            name: name.to_string(),
            instances: Ok(instances),
            supported: None,
            disposed: Arc::new(AtomicBool::new(false)),
            watched_services: Arc::new(Mutex::new(Vec::new())),
        })
    }
}

#[async_trait]
impl DiscoveryQuery for MockDiscoveryClient {
    fn client_name(&self) -> &str {
        &self.name
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        match &self.instances {
            Ok(insts) => Ok(insts.clone()),
            Err(e) => Err(DiscoveryError::from_anyhow(
                "mock",
                "获取实例",
                anyhow::anyhow!("{}", e),
            )),
        }
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
}

#[async_trait]
impl DiscoveryClient for MockDiscoveryClient {
    fn supports_service(&self, service_name: &str) -> bool {
        match &self.supported {
            Some(s) => s == service_name,
            None => true,
        }
    }

    async fn dispose(&self) -> Result<()> {
        self.disposed.store(true, Ordering::Release);
        Ok(())
    }

    async fn watch_service(&self, service_name: &str) -> Result<watch::Receiver<InstanceSnapshot>> {
        self.watched_services.lock().push(service_name.to_string());
        let snap: InstanceSnapshot = match &self.instances {
            Ok(insts) => insts
                .iter()
                .cloned()
                .map(Arc::new)
                .collect::<Vec<_>>()
                .into(),
            Err(_) => Vec::new().into(),
        };
        let (tx, rx) = watch::channel(snap);
        std::mem::forget(tx);
        Ok(rx)
    }
}

fn inst(id: &str, svc: &str, port: u16) -> ServiceInstance {
    ServiceInstance {
        instance_id: id.to_string(),
        service_name: svc.to_string(),
        ip: "127.0.0.1".to_string(),
        port,
        weight: 100,
        metadata: HashMap::new(),
        sni_host: None,
    }
}

#[tokio::test]
async fn test_composite_discovery_all_success() {
    let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
    let client2 = MockDiscoveryClient::new_arc("n1", "Nacos", vec![inst("2", "test", 8081)]);

    let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
    let res = composite.get_instances("test").await.unwrap();
    assert_eq!(res.len(), 2);
}

#[tokio::test]
async fn test_composite_discovery_partial_failure() {
    let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
    let client2 = Arc::new(MockDiscoveryClient {
        id: "n1".to_string(),
        name: "Nacos".to_string(),
        instances: Err(DiscoveryError::from_anyhow(
            "n1",
            "获取实例",
            anyhow::anyhow!("Nacos connection failed"),
        )),
        supported: None,
        disposed: Arc::new(AtomicBool::new(false)),
        watched_services: Arc::new(Mutex::new(Vec::new())),
    }) as Arc<dyn DiscoveryClient>;

    let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
    let res = composite.get_instances("test").await.unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].instance_id, "1");
}

struct MockServicesFailureClient {
    id: String,
    fail_services: bool,
    watch_tx: watch::Sender<InstanceSnapshot>,
}

impl MockServicesFailureClient {
    fn new(id: &str, fail_services: bool) -> Self {
        let (watch_tx, _) = watch::channel(Vec::new().into());
        Self {
            id: id.to_string(),
            fail_services,
            watch_tx,
        }
    }
}

#[async_trait]
impl DiscoveryQuery for MockServicesFailureClient {
    fn client_name(&self) -> &str {
        "Static"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        Ok(vec![])
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        if self.fail_services {
            Err(DiscoveryError::from_anyhow(
                self.id.clone(),
                "获取实例",
                anyhow::anyhow!("nacos down"),
            ))
        } else {
            Ok(vec!["svc-a".to_string(), "svc-b".to_string()])
        }
    }
}

#[async_trait]
impl DiscoveryClient for MockServicesFailureClient {
    async fn watch_service(
        &self,
        _service_name: &str,
    ) -> Result<watch::Receiver<InstanceSnapshot>> {
        Ok(self.watch_tx.subscribe())
    }
}

#[tokio::test]
async fn test_get_services_any_client_failure_returns_err() {
    let ok1 = Arc::new(MockServicesFailureClient::new("s1", false)) as Arc<dyn DiscoveryClient>;
    let ok2 = Arc::new(MockServicesFailureClient::new("s2", false)) as Arc<dyn DiscoveryClient>;
    let composite = CompositeDiscoveryClient::new(vec![ok1.clone(), ok2]);
    let mut svcs = composite.get_services().await.expect("全部成功应返回并集");
    svcs.sort();
    assert_eq!(svcs, vec!["svc-a".to_string(), "svc-b".to_string()]);

    let bad = Arc::new(MockServicesFailureClient::new("n1", true)) as Arc<dyn DiscoveryClient>;
    let composite = CompositeDiscoveryClient::new(vec![ok1, bad]);
    let err = composite
        .get_services()
        .await
        .expect_err("任一子源失败应整体返回 Err");
    assert!(
        format!("{err}").contains("n1"),
        "错误信息应指明失败的源 id,实际: {err}"
    );
    assert!(matches!(err, DiscoveryError::ServicesFailed { .. }));
}

#[tokio::test]
async fn test_composite_discovery_all_failure() {
    let client1 = Arc::new(MockDiscoveryClient {
        id: "s1".to_string(),
        name: "Static".to_string(),
        instances: Err(DiscoveryError::from_anyhow(
            "s1",
            "获取实例",
            anyhow::anyhow!("Static config error"),
        )),
        supported: None,
        disposed: Arc::new(AtomicBool::new(false)),
        watched_services: Arc::new(Mutex::new(Vec::new())),
    }) as Arc<dyn DiscoveryClient>;
    let client2 = Arc::new(MockDiscoveryClient {
        id: "n1".to_string(),
        name: "Nacos".to_string(),
        instances: Err(DiscoveryError::from_anyhow(
            "n1",
            "获取实例",
            anyhow::anyhow!("Nacos timeout"),
        )),
        supported: None,
        disposed: Arc::new(AtomicBool::new(false)),
        watched_services: Arc::new(Mutex::new(Vec::new())),
    }) as Arc<dyn DiscoveryClient>;

    let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
    let err = composite
        .get_instances("test")
        .await
        .expect_err("所有子源失败应返回聚合错误");
    assert!(matches!(err, DiscoveryError::AllInstancesFailed { .. }));
    let err_msg = format!("{err:?}");
    assert!(err_msg.contains("Static config error"));
    assert!(err_msg.contains("Nacos timeout"));
}

struct FlakyFetchClient {
    id: String,
    fail_first: AtomicUsize,
    instances: Vec<ServiceInstance>,
}

#[async_trait]
impl DiscoveryQuery for FlakyFetchClient {
    fn client_name(&self) -> &str {
        "Nacos"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        if self.fail_first.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(DiscoveryError::from_anyhow(
                self.id.clone(),
                "获取实例",
                anyhow::anyhow!("Nacos 暂不可达"),
            ));
        }
        Ok(self.instances.clone())
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
}

#[async_trait]
impl DiscoveryClient for FlakyFetchClient {
    async fn watch_service(&self, service_name: &str) -> Result<watch::Receiver<InstanceSnapshot>> {
        let initial: InstanceSnapshot = self
            .get_instances(service_name)
            .await?
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>()
            .into();
        let (tx, rx) = watch::channel(initial);
        std::mem::forget(tx);
        Ok(rx)
    }
}

#[tokio::test]
async fn test_watch_initial_fetch_failure_is_backfilled_by_retry() {
    let fast = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
    let flaky = Arc::new(FlakyFetchClient {
        id: "n1".to_string(),
        fail_first: AtomicUsize::new(0),
        instances: vec![inst("2", "test", 8081)],
    }) as Arc<dyn DiscoveryClient>;
    let composite = CompositeDiscoveryClient::new(vec![fast, flaky]);

    let mut rx = composite.watch_service("test").await.unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if rx.borrow().len() >= 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "重试应在 10s 内补齐失败源的实例,当前: {}",
            rx.borrow().len()
        );
        let _ = tokio::time::timeout(Duration::from_millis(200), rx.changed()).await;
    }
    let last = rx.borrow().clone();
    assert_eq!(last.len(), 2, "重试成功后合并结果应含两个源的实例");
    let ids: Vec<&str> = last.iter().map(|i| i.instance_id.as_str()).collect();
    assert!(ids.contains(&"1") && ids.contains(&"2"));
}

#[tokio::test(start_paused = true)]
async fn test_retry_result_discarded_after_same_id_replacement() {
    let old = Arc::new(FlakyFetchClient {
        id: "n1".to_string(),
        fail_first: AtomicUsize::new(0),
        instances: vec![inst("old", "test", 8080)],
    }) as Arc<dyn DiscoveryClient>;
    let fast = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8082)]);
    let composite = CompositeDiscoveryClient::new(vec![fast, old]);

    let rx = composite.watch_service("test").await.unwrap();

    let new = MockDiscoveryClient::new_arc("n1", "Nacos", vec![inst("new", "test", 8081)]);
    composite.add_client(new).await;

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let last = rx.borrow().clone();
    assert!(
        last.iter().any(|i| i.instance_id == "new"),
        "合并结果应含新源实例"
    );
    assert!(
        !last.iter().any(|i| i.instance_id == "old"),
        "同 id 替换后旧源的重试结果必须被丢弃"
    );
}

#[tokio::test]
async fn test_watch_dedup_wins_by_config_order() {
    let mut inst_s1 = inst("dup", "test", 8080);
    inst_s1.metadata.insert("src".to_string(), "s1".to_string());
    let mut inst_n1 = inst("dup", "test", 8081);
    inst_n1.metadata.insert("src".to_string(), "n1".to_string());
    let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst_s1]);
    let client2 = MockDiscoveryClient::new_arc("n1", "Nacos", vec![inst_n1]);
    let composite = CompositeDiscoveryClient::new(vec![client1, client2]);

    let pulled = composite.get_instances("test").await.unwrap();
    assert_eq!(pulled.len(), 1);
    assert_eq!(
        pulled[0].metadata.get("src").map(|s| s.as_str()),
        Some("s1")
    );

    let rx = composite.watch_service("test").await.unwrap();
    let got = rx.borrow().clone();
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0].metadata.get("src").map(|s| s.as_str()),
        Some("s1"),
        "订阅去重胜者必须与 get_instances 一致(配置列表序)"
    );
}

struct ManualPushClient {
    id: String,
    instances: Vec<ServiceInstance>,
    tx: Mutex<Option<watch::Sender<InstanceSnapshot>>>,
}

#[async_trait]
impl DiscoveryQuery for ManualPushClient {
    fn client_name(&self) -> &str {
        "Static"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        Ok(self.instances.clone())
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
}

#[async_trait]
impl DiscoveryClient for ManualPushClient {
    async fn watch_service(
        &self,
        _service_name: &str,
    ) -> Result<watch::Receiver<InstanceSnapshot>> {
        let snap: InstanceSnapshot = self
            .instances
            .iter()
            .cloned()
            .map(Arc::new)
            .collect::<Vec<_>>()
            .into();
        let (tx, rx) = watch::channel(snap);
        *self.tx.lock() = Some(tx);
        Ok(rx)
    }
}

#[tokio::test]
async fn test_late_push_from_replaced_client_discarded() {
    let old_concrete = Arc::new(ManualPushClient {
        id: "n1".to_string(),
        instances: vec![inst("old", "test", 8080)],
        tx: Mutex::new(None),
    });
    let old: Arc<dyn DiscoveryClient> = old_concrete.clone();
    let fast = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8082)]);
    let composite = CompositeDiscoveryClient::new(vec![fast, old]);

    let rx = composite.watch_service("test").await.unwrap();

    let new = ManualPushClient {
        id: "n1".to_string(),
        instances: vec![inst("new", "test", 8081)],
        tx: Mutex::new(None),
    };
    composite.add_client(Arc::new(new)).await;

    if let Some(old_tx) = old_concrete.tx.lock().as_ref() {
        let snap: InstanceSnapshot = vec![Arc::new(inst("old", "test", 8080))].into();
        old_tx.send_replace(snap);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    let last = rx.borrow().clone();
    assert!(
        last.iter().any(|i| i.instance_id == "new"),
        "合并结果应含新客户端实例"
    );
    assert!(
        !last.iter().any(|i| i.instance_id == "old"),
        "旧客户端的晚到推送必须被丢弃"
    );
}

#[tokio::test]
async fn test_composite_add_remove_client() {
    let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
    let composite = CompositeDiscoveryClient::new(vec![client1]);
    assert_eq!(composite.client_ids(), vec!["s1".to_string()]);

    let client2 = MockDiscoveryClient::new_arc("s2", "Static", vec![inst("2", "test", 8081)]);
    composite.add_client(client2).await;
    assert_eq!(
        composite.client_ids(),
        vec!["s1".to_string(), "s2".to_string()]
    );
    let res = composite.get_instances("test").await.unwrap();
    assert_eq!(res.len(), 2);

    let client2_update =
        MockDiscoveryClient::new_arc("s2", "Static", vec![inst("3", "test", 8082)]);
    composite.add_client(client2_update).await;
    let res = composite.get_instances("test").await.unwrap();
    assert!(res.iter().any(|i| i.instance_id == "3"));
    assert!(!res.iter().any(|i| i.instance_id == "2"));

    assert!(composite.remove_client("s1").await);
    assert_eq!(composite.client_ids(), vec!["s2".to_string()]);
    let res = composite.get_instances("test").await.unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].instance_id, "3");

    assert!(!composite.remove_client("nope").await);
}

#[tokio::test]
async fn test_add_new_client_registers_existing_subscriptions() {
    let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
    let composite = CompositeDiscoveryClient::new(vec![client1]);

    let rx = composite.watch_service("test").await.unwrap();
    assert_eq!(rx.borrow().len(), 1);

    let client2 = MockDiscoveryClient::new_arc("s2", "Static", vec![inst("2", "test", 8081)]);
    composite.add_client(client2).await;

    let last = rx.borrow().clone();
    assert_eq!(last.len(), 2);
    let ids: Vec<&str> = last.iter().map(|i| i.instance_id.as_str()).collect();
    assert!(ids.contains(&"1") && ids.contains(&"2"));
}

#[tokio::test]
async fn test_add_client_respects_supports_service() {
    let client1 = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "other", 8080)]);
    let composite = CompositeDiscoveryClient::new(vec![client1]);
    let _rx = composite.watch_service("other").await.unwrap();

    let watched = Arc::new(Mutex::new(Vec::new()));
    let dns_like = Arc::new(MockDiscoveryClient {
        id: "dns-1".to_string(),
        name: "DNS".to_string(),
        instances: Ok(vec![]),
        supported: Some("only-dns.example.com".to_string()),
        disposed: Arc::new(AtomicBool::new(false)),
        watched_services: watched.clone(),
    }) as Arc<dyn DiscoveryClient>;
    composite.add_client(dns_like).await;

    assert!(
        watched.lock().is_empty(),
        "add_client 不应对不支持该服务的源发起 watch 订阅"
    );
}

struct SlowRemoveClient {
    id: String,
    started: Arc<tokio::sync::Notify>,
    proceed: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl DiscoveryQuery for SlowRemoveClient {
    fn client_name(&self) -> &str {
        "Slow"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        self.started.notify_one();
        self.proceed.notified().await;
        Ok(vec![inst("ghost", "test", 9000)])
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
}

#[async_trait]
impl DiscoveryClient for SlowRemoveClient {
    async fn watch_service(&self, service_name: &str) -> Result<watch::Receiver<InstanceSnapshot>> {
        let initial: InstanceSnapshot = self
            .get_instances(service_name)
            .await?
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>()
            .into();
        let (tx, rx) = watch::channel(initial);
        std::mem::forget(tx);
        Ok(rx)
    }
}

#[tokio::test]
async fn test_remove_client_mid_fetch_does_not_leak_cache() {
    let fast = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
    let composite = Arc::new(CompositeDiscoveryClient::new(vec![fast]));
    let rx = composite.watch_service("test").await.unwrap();

    let started = Arc::new(tokio::sync::Notify::new());
    let proceed = Arc::new(tokio::sync::Notify::new());
    let slow = Arc::new(SlowRemoveClient {
        id: "slow".to_string(),
        started: started.clone(),
        proceed: proceed.clone(),
    }) as Arc<dyn DiscoveryClient>;

    let comp_add = composite.clone();
    let add_task = tokio::spawn(async move {
        comp_add.add_client(slow).await;
    });

    started.notified().await;
    assert!(composite.remove_client("slow").await);
    proceed.notify_one();
    add_task.await.unwrap();

    let last = rx.borrow().clone();
    assert!(
        !last.iter().any(|i| i.instance_id == "ghost"),
        "已移除源在途 get_instances 返回后不得回写污染缓存"
    );
}

struct AlwaysFailApplicableClient {
    id: String,
}

#[async_trait]
impl DiscoveryQuery for AlwaysFailApplicableClient {
    fn client_name(&self) -> &str {
        "Nacos"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        Err(DiscoveryError::from_anyhow(
            "fetch",
            "获取实例",
            anyhow::anyhow!("fetch failed"),
        ))
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
}

#[async_trait]
impl DiscoveryClient for AlwaysFailApplicableClient {
    async fn watch_service(
        &self,
        _service_name: &str,
    ) -> Result<watch::Receiver<InstanceSnapshot>> {
        Err(DiscoveryError::from_anyhow(
            "watch",
            "订阅服务",
            anyhow::anyhow!("watch failed"),
        ))
    }
}

#[tokio::test]
async fn test_watch_service_all_applicable_failed_with_dns_source() {
    let dns_irrelevant = Arc::new(MockDiscoveryClient {
        id: "dns-1".to_string(),
        name: "DNS".to_string(),
        instances: Ok(vec![]),
        supported: Some("other.example.com".to_string()),
        disposed: Arc::new(AtomicBool::new(false)),
        watched_services: Arc::new(Mutex::new(Vec::new())),
    }) as Arc<dyn DiscoveryClient>;
    let failing = Arc::new(AlwaysFailApplicableClient {
        id: "n1".to_string(),
    }) as Arc<dyn DiscoveryClient>;

    let composite = CompositeDiscoveryClient::new(vec![dns_irrelevant, failing]);
    let res = composite.watch_service("svc-a").await;
    assert!(
        res.is_err(),
        "仅计数适用子源，全部适用子源均失败时应回滚并返回 Err"
    );
}

#[tokio::test]
async fn test_composite_dispose_cancels_and_disposes_children() {
    let disposed1 = Arc::new(AtomicBool::new(false));
    let disposed2 = Arc::new(AtomicBool::new(false));
    let c1 = Arc::new(MockDiscoveryClient {
        id: "c1".to_string(),
        name: "Static".to_string(),
        instances: Ok(vec![inst("1", "svc", 8080)]),
        supported: None,
        disposed: disposed1.clone(),
        watched_services: Arc::new(Mutex::new(Vec::new())),
    }) as Arc<dyn DiscoveryClient>;
    let c2 = Arc::new(MockDiscoveryClient {
        id: "c2".to_string(),
        name: "Static".to_string(),
        instances: Ok(vec![inst("2", "svc", 8081)]),
        supported: None,
        disposed: disposed2.clone(),
        watched_services: Arc::new(Mutex::new(Vec::new())),
    }) as Arc<dyn DiscoveryClient>;

    let composite = CompositeDiscoveryClient::new(vec![c1, c2]);
    let mut rx = composite.watch_service("svc").await.unwrap();
    let _ = rx.borrow_and_update();
    composite.dispose().await.unwrap();

    assert!(disposed1.load(Ordering::Acquire));
    assert!(disposed2.load(Ordering::Acquire));
    let changed = tokio::time::timeout(Duration::from_secs(1), rx.changed())
        .await
        .expect("优雅停机后活跃订阅通道应及时关闭");
    assert!(changed.is_err(), "优雅停机必须让接收端感知订阅终止");
    assert!(
        composite.watch_service("svc").await.is_err(),
        "停机后不得重新建立订阅"
    );
    assert!(composite.get_instances("svc").await.is_err());
}

#[tokio::test]
async fn test_last_receiver_drop_auto_removes_composite_subscription() {
    let client = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
    let composite = CompositeDiscoveryClient::new(vec![client]);
    let rx = composite.watch_service("test").await.expect("建立订阅");
    assert_eq!(composite.subscriptions.entries_with_services().len(), 1);

    drop(rx);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if composite.subscriptions.entries_with_services().is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("最后接收端释放后应自动清理聚合订阅");
}

struct ReconnectDiscoveryClient {
    calls: AtomicUsize,
    first_tx: Mutex<Option<watch::Sender<InstanceSnapshot>>>,
}

#[async_trait]
impl DiscoveryQuery for ReconnectDiscoveryClient {
    fn client_name(&self) -> &str {
        "Reconnect"
    }

    fn client_id(&self) -> &str {
        "reconnect"
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        Ok(vec![inst("1", "svc", 8080)])
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec!["svc".to_string()])
    }
}

#[async_trait]
impl DiscoveryClient for ReconnectDiscoveryClient {
    async fn watch_service(
        &self,
        _service_name: &str,
    ) -> Result<watch::Receiver<InstanceSnapshot>> {
        let call = self.calls.fetch_add(1, Ordering::AcqRel);
        let snapshot: InstanceSnapshot = vec![Arc::new(inst("1", "svc", 8080))].into();
        let (tx, rx) = watch::channel(snapshot);
        if call == 0 {
            *self.first_tx.lock() = Some(tx);
        } else {
            std::mem::forget(tx);
        }
        Ok(rx)
    }
}

#[tokio::test]
async fn test_watch_reconnects_after_source_channel_closes() {
    let client = Arc::new(ReconnectDiscoveryClient {
        calls: AtomicUsize::new(0),
        first_tx: Mutex::new(None),
    });
    let composite = CompositeDiscoveryClient::new(vec![client.clone() as Arc<dyn DiscoveryClient>]);
    let _rx = composite.watch_service("svc").await.expect("建立订阅");

    let first_tx = client.first_tx.lock().take();
    drop(first_tx);

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if client.calls.load(Ordering::Acquire) >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("watch 断开后应自动重新订阅");
}

#[tokio::test]
async fn test_aggregator_abnormal_exit_closes_subscription_channel() {
    let client = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "svc", 8080)]);
    let composite = CompositeDiscoveryClient::new(vec![client]);
    let mut rx = composite.watch_service("svc").await.expect("建立订阅");
    let _ = rx.borrow_and_update();

    let entries = composite.subscriptions.entries();
    assert_eq!(entries.len(), 1);
    entries[0].abort_aggregator();
    // 测试持有的条目强引用不属于生产接收端生命周期，释放后才能验证发送端随任务退出而销毁
    drop(entries);

    tokio::time::timeout(Duration::from_secs(1), async {
        while !composite.subscriptions.entries_with_services().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("异常退出的订阅条目应被回收");

    let changed = tokio::time::timeout(Duration::from_secs(1), rx.changed())
        .await
        .expect("聚合任务异常退出后接收端不应永久挂起");
    assert!(
        changed.is_err(),
        "聚合任务异常退出后订阅通道必须关闭，使接收端感知订阅终止"
    );
}
