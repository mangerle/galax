use super::*;
use crate::ServiceInstance;
use crate::client::{DiscoveryClient, SubscriptionToken};
use anyhow::Result;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct MockDiscoveryClient {
    id: String,
    name: String,
    instances: Result<Vec<ServiceInstance>>,
}

impl MockDiscoveryClient {
    fn new_arc(id: &str, name: &str, instances: Vec<ServiceInstance>) -> Arc<dyn DiscoveryClient> {
        Arc::new(Self {
            id: id.to_string(),
            name: name.to_string(),
            instances: Ok(instances),
        })
    }
}

#[async_trait]
impl DiscoveryClient for MockDiscoveryClient {
    fn client_name(&self) -> &str {
        &self.name
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        match &self.instances {
            Ok(insts) => Ok(insts.clone()),
            Err(e) => Err(anyhow::anyhow!("{}", e)),
        }
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    async fn subscribe(
        &self,
        _service_name: &str,
        _callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        Ok(SubscriptionToken::new())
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
        active_conns: Arc::new(AtomicUsize::new(0)),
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
        instances: Err(anyhow::anyhow!("Nacos connection failed")),
    }) as Arc<dyn DiscoveryClient>;

    let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
    let res = composite.get_instances("test").await.unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].instance_id, "1");
}

struct MockServicesFailureClient {
    id: String,
    fail_services: bool,
}

#[async_trait]
impl DiscoveryClient for MockServicesFailureClient {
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
            Err(anyhow::anyhow!("nacos down"))
        } else {
            Ok(vec!["svc-a".to_string(), "svc-b".to_string()])
        }
    }
}

#[tokio::test]
async fn test_get_services_any_client_failure_returns_err() {
    let ok1 = Arc::new(MockServicesFailureClient {
        id: "s1".to_string(),
        fail_services: false,
    }) as Arc<dyn DiscoveryClient>;
    let ok2 = Arc::new(MockServicesFailureClient {
        id: "s2".to_string(),
        fail_services: false,
    }) as Arc<dyn DiscoveryClient>;
    let composite = CompositeDiscoveryClient::new(vec![ok1.clone(), ok2]);
    let mut svcs = composite.get_services().await.expect("全部成功应返回并集");
    svcs.sort();
    assert_eq!(svcs, vec!["svc-a".to_string(), "svc-b".to_string()]);

    let bad = Arc::new(MockServicesFailureClient {
        id: "n1".to_string(),
        fail_services: true,
    }) as Arc<dyn DiscoveryClient>;
    let composite = CompositeDiscoveryClient::new(vec![ok1.clone(), bad]);
    let err = composite
        .get_services()
        .await
        .expect_err("任一子源失败应整体返回 Err");
    assert!(
        format!("{err}").contains("n1"),
        "错误信息应指明失败的源 id,实际: {err}"
    );
}

#[tokio::test]
async fn test_composite_discovery_all_failure() {
    let client1 = Arc::new(MockDiscoveryClient {
        id: "s1".to_string(),
        name: "Static".to_string(),
        instances: Err(anyhow::anyhow!("Static config error")),
    }) as Arc<dyn DiscoveryClient>;
    let client2 = Arc::new(MockDiscoveryClient {
        id: "n1".to_string(),
        name: "Nacos".to_string(),
        instances: Err(anyhow::anyhow!("Nacos timeout")),
    }) as Arc<dyn DiscoveryClient>;

    let composite = CompositeDiscoveryClient::new(vec![client1, client2]);
    let res = composite.get_instances("test").await;
    assert!(res.is_err());
    let err_msg = format!("{:?}", res.err().unwrap());
    assert!(err_msg.contains("Static config error"));
    assert!(err_msg.contains("Nacos timeout"));
}

struct FlakyFetchClient {
    id: String,
    fail_first: AtomicUsize,
    instances: Vec<ServiceInstance>,
}

#[async_trait]
impl DiscoveryClient for FlakyFetchClient {
    fn client_name(&self) -> &str {
        "Nacos"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        if self.fail_first.fetch_add(1, Ordering::Relaxed) == 0 {
            return Err(anyhow::anyhow!("Nacos 暂不可达"));
        }
        Ok(self.instances.clone())
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    async fn subscribe(
        &self,
        _service_name: &str,
        _callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        Ok(SubscriptionToken::new())
    }
}

#[tokio::test]
async fn test_subscribe_initial_fetch_failure_is_backfilled_by_retry() {
    let fast = MockDiscoveryClient::new_arc("s1", "Static", vec![inst("1", "test", 8080)]);
    let flaky = Arc::new(FlakyFetchClient {
        id: "n1".to_string(),
        fail_first: AtomicUsize::new(0),
        instances: vec![inst("2", "test", 8081)],
    }) as Arc<dyn DiscoveryClient>;
    let composite = CompositeDiscoveryClient::new(vec![fast, flaky]);

    let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
    let received_clone = received.clone();
    composite
        .subscribe(
            "test",
            Arc::new(move |insts| {
                received_clone
                    .lock()
                    .push(insts.iter().map(|i| (**i).clone()).collect());
            }),
        )
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let last = {
            let got = received.lock();
            got.last().map(|v| v.len()).unwrap_or(0)
        };
        if last >= 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "重试应在 10s 内补齐失败源的实例,当前合并结果: {:?}",
            received.lock().iter().map(|v| v.len()).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let got = received.lock();
    let last = got.last().expect("应有合并回调");
    assert_eq!(last.len(), 2, "重试成功后合并结果应含两个源的实例");
    let ids: Vec<&str> = last.iter().map(|i| i.instance_id.as_str()).collect();
    assert!(ids.contains(&"1") && ids.contains(&"2"));
}

#[tokio::test]
async fn test_retry_result_discarded_after_same_id_replacement() {
    let old = Arc::new(FlakyFetchClient {
        id: "n1".to_string(),
        fail_first: AtomicUsize::new(0),
        instances: vec![inst("old", "test", 8080)],
    }) as Arc<dyn DiscoveryClient>;
    let composite = CompositeDiscoveryClient::new(vec![old]);

    let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
    let received_clone = received.clone();
    composite
        .subscribe(
            "test",
            Arc::new(move |insts| {
                received_clone
                    .lock()
                    .push(insts.iter().map(|i| (**i).clone()).collect());
            }),
        )
        .await
        .unwrap();

    let new = MockDiscoveryClient::new_arc("n1", "Nacos", vec![inst("new", "test", 8081)]);
    composite.add_client(new).await;

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let got = received.lock();
    let last = got.last().expect("应有合并回调");
    assert!(
        last.iter().any(|i| i.instance_id == "new"),
        "合并结果应含新源实例,实际: {:?}",
        last.iter()
            .map(|i| i.instance_id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        !last.iter().any(|i| i.instance_id == "old"),
        "同 id 替换后旧源的重试结果必须被丢弃,实际: {:?}",
        last.iter()
            .map(|i| i.instance_id.as_str())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn test_subscribe_dedup_wins_by_config_order() {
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

    let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
    let received_clone = received.clone();
    composite
        .subscribe(
            "test",
            Arc::new(move |insts| {
                received_clone
                    .lock()
                    .push(insts.iter().map(|i| (**i).clone()).collect());
            }),
        )
        .await
        .unwrap();
    let got = received.lock();
    assert_eq!(got.len(), 1, "subscribe 应下发一次初始合并快照");
    assert_eq!(got[0].len(), 1);
    assert_eq!(
        got[0][0].metadata.get("src").map(|s| s.as_str()),
        Some("s1"),
        "订阅去重胜者必须与 get_instances 一致(配置列表序),而非 client_id 字典序"
    );
}

struct PushOnDisposeClient {
    id: String,
    instances: Result<Vec<ServiceInstance>>,
    callback: Mutex<Option<DiscoveryCallback>>,
}

#[async_trait]
impl DiscoveryClient for PushOnDisposeClient {
    fn client_name(&self) -> &str {
        "Static"
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn dispose(&self) -> Result<()> {
        if let Some(cb) = self.callback.lock().take() {
            let snap: InstanceSnapshot = self
                .instances
                .as_ref()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(Arc::new)
                .collect::<Vec<_>>()
                .into();
            cb(snap);
        }
        Ok(())
    }

    async fn get_instances(&self, _service_name: &str) -> Result<Vec<ServiceInstance>> {
        match &self.instances {
            Ok(insts) => Ok(insts.clone()),
            Err(e) => Err(anyhow::anyhow!("{}", e)),
        }
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }

    async fn subscribe(
        &self,
        _service_name: &str,
        callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        *self.callback.lock() = Some(callback);
        Ok(SubscriptionToken::new())
    }
}

#[tokio::test]
async fn test_remove_client_cleans_inflight_push_during_dispose() {
    let client = Arc::new(PushOnDisposeClient {
        id: "s1".to_string(),
        instances: Ok(vec![inst("1", "test", 8080)]),
        callback: Mutex::new(None),
    }) as Arc<dyn DiscoveryClient>;
    let composite = CompositeDiscoveryClient::new(vec![client]);

    let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
    let received_clone = received.clone();
    composite
        .subscribe(
            "test",
            Arc::new(move |insts| {
                received_clone
                    .lock()
                    .push(insts.iter().map(|i| (**i).clone()).collect());
            }),
        )
        .await
        .unwrap();

    assert!(composite.remove_client("s1").await);

    let got = received.lock();
    let last = got.last().expect("dispose 后应触发最终合并回调");
    assert!(
        last.is_empty(),
        "dispose 期间在途推送重新插回的实例必须被复查清理,不得永久残留"
    );
}

struct ManualPushClient {
    id: String,
    instances: Vec<ServiceInstance>,
    callback: Mutex<Option<DiscoveryCallback>>,
}

#[async_trait]
impl DiscoveryClient for ManualPushClient {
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

    async fn subscribe(
        &self,
        _service_name: &str,
        callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        *self.callback.lock() = Some(callback);
        Ok(SubscriptionToken::new())
    }
}

#[tokio::test]
async fn test_late_push_from_replaced_client_discarded() {
    let old_concrete = Arc::new(ManualPushClient {
        id: "n1".to_string(),
        instances: vec![inst("old", "test", 8080)],
        callback: Mutex::new(None),
    });
    let old: Arc<dyn DiscoveryClient> = old_concrete.clone();
    let composite = CompositeDiscoveryClient::new(vec![old]);

    let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
    let received_clone = received.clone();
    composite
        .subscribe(
            "test",
            Arc::new(move |insts| {
                received_clone
                    .lock()
                    .push(insts.iter().map(|i| (**i).clone()).collect());
            }),
        )
        .await
        .unwrap();

    let new = ManualPushClient {
        id: "n1".to_string(),
        instances: vec![inst("new", "test", 8081)],
        callback: Mutex::new(None),
    };
    composite.add_client(Arc::new(new)).await;

    let old_cb = old_concrete.callback.lock().clone();
    let snap: InstanceSnapshot = vec![Arc::new(inst("old", "test", 8080))].into();
    old_cb.expect("旧客户端应已注册回调")(snap);
    tokio::task::yield_now().await;

    let got = received.lock();
    let last = got.last().expect("应有合并回调");
    assert!(
        last.iter().any(|i| i.instance_id == "new"),
        "合并结果应含新客户端实例,实际: {:?}",
        last.iter()
            .map(|i| i.instance_id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(
        !last.iter().any(|i| i.instance_id == "old"),
        "旧客户端的晚到推送必须被丢弃,实际: {:?}",
        last.iter()
            .map(|i| i.instance_id.as_str())
            .collect::<Vec<_>>()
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
    assert_eq!(
        composite.client_ids(),
        vec!["s1".to_string(), "s2".to_string()]
    );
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

    let received: Arc<Mutex<Vec<Vec<ServiceInstance>>>> = Arc::new(Mutex::new(vec![]));
    let received_clone = received.clone();
    composite
        .subscribe(
            "test",
            Arc::new(move |insts| {
                received_clone
                    .lock()
                    .push(insts.iter().map(|i| (**i).clone()).collect());
            }),
        )
        .await
        .unwrap();

    assert_eq!(received.lock().last().unwrap().len(), 1);

    // 动态添加一个全新的子源 (非替换)
    let client2 = MockDiscoveryClient::new_arc("s2", "Static", vec![inst("2", "test", 8081)]);
    composite.add_client(client2).await;

    // 新子源添加后，已有订阅应能收到合并更新，包含 2 个实例
    let got = received.lock();
    let last = got.last().expect("add_client 后应触发订阅回调");
    assert_eq!(last.len(), 2);
    let ids: Vec<&str> = last.iter().map(|i| i.instance_id.as_str()).collect();
    assert!(ids.contains(&"1") && ids.contains(&"2"));
}
