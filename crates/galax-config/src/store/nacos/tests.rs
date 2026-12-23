//! Nacos 配置仓库与变更源单元测试。

use std::time::Duration;

use super::client::NacosStoredConfig;
use super::*;
use crate::parse_dynamic_config;
use crate::store::contracts::ConfigChange;
use galax_model::{DynamicConfig, Predicates, RouteDefinition, RuntimeConfig};

const VALID_DYNAMIC_YAML: &str = "routes: []\nglobal_plugins: []\nservices: {}\n";

#[tokio::test]
async fn consumer_deduplicates_updates_and_stops_gracefully() {
    let emitter = ChangeEmitter::new();
    let mut rx = emitter.subscribe();
    let pending = Arc::new(parking_lot::Mutex::new(None));
    let wake = Arc::new(tokio::sync::Notify::new());
    let shutdown = CancellationToken::new();
    let task = spawn_nacos_consumer(
        pending.clone(),
        wake.clone(),
        emitter.clone(),
        shutdown.clone(),
        None,
    );

    *pending.lock() = Some(PendingConfigPush {
        content: VALID_DYNAMIC_YAML.to_string(),
        revision: 1,
    });
    wake.notify_one();
    let change = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("首次推送应触发广播")
        .expect("广播通道应保持打开");
    match change {
        ConfigChange::Snapshot { revision, .. } => assert_eq!(revision, 1),
        ConfigChange::Invalidated => panic!("Nacos 推送不应广播失效事件"),
    }

    *pending.lock() = Some(PendingConfigPush {
        content: VALID_DYNAMIC_YAML.to_string(),
        revision: 2,
    });
    wake.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err(),
        "相同推送内容应被指纹去重"
    );

    let invalid = "routes: \"not-a-list\"\n".to_string();
    *pending.lock() = Some(PendingConfigPush {
        content: invalid.clone(),
        revision: 3,
    });
    wake.notify_one();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !emitter.is_content_known(&invalid) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("非法推送应被记录为已观测内容，避免重复解析");
    assert!(rx.try_recv().is_err(), "非法推送不得广播事件");

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("消费任务应响应停机信号退出")
        .expect("消费任务不应 panic");
}

#[test]
fn listener_merges_latest_push_and_assigns_monotonic_revision() {
    let listener = NacosConfigListener {
        pending: Arc::new(parking_lot::Mutex::new(None)),
        wake: Arc::new(tokio::sync::Notify::new()),
        revision_clock: RevisionClock::new(),
    };
    NacosConfigPushListener::on_push(&listener, "first".to_string(), "md5-1".to_string());
    assert_eq!(
        listener
            .pending
            .lock()
            .as_ref()
            .expect("首次推送应写入邮箱")
            .revision,
        1
    );
    NacosConfigPushListener::on_push(&listener, "second".to_string(), "md5-2".to_string());
    let pending = listener.pending.lock();
    let pending = pending.as_ref().expect("第二次推送应写入邮箱");
    assert_eq!(pending.content, "second");
    assert_eq!(
        pending.revision, 2,
        "推送合并邮箱应保留最新内容与更大修订号"
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PublishCall {
    data_id: String,
    group: String,
    content: String,
    cas_md5: String,
}

struct FakeNacosClient {
    fetch_result: parking_lot::Mutex<Result<Option<NacosStoredConfig>, String>>,
    publish_result: parking_lot::Mutex<Result<bool, String>>,
    listener_result: parking_lot::Mutex<Result<(), String>>,
    hang_listener: bool,
    publish_calls: parking_lot::Mutex<Vec<PublishCall>>,
    listener_calls: parking_lot::Mutex<usize>,
    removed_listeners: parking_lot::Mutex<Vec<u64>>,
}

impl FakeNacosClient {
    fn new(
        fetch_result: Result<Option<NacosStoredConfig>, String>,
        publish_result: Result<bool, String>,
        listener_result: Result<(), String>,
    ) -> Self {
        Self {
            fetch_result: parking_lot::Mutex::new(fetch_result),
            publish_result: parking_lot::Mutex::new(publish_result),
            listener_result: parking_lot::Mutex::new(listener_result),
            hang_listener: false,
            publish_calls: parking_lot::Mutex::new(Vec::new()),
            listener_calls: parking_lot::Mutex::new(0),
            removed_listeners: parking_lot::Mutex::new(Vec::new()),
        }
    }

    fn hanging_listener(mut self) -> Self {
        self.hang_listener = true;
        self
    }
}

#[async_trait]
impl NacosConfigClient for FakeNacosClient {
    async fn get_config(
        &self,
        _data_id: &str,
        _group: &str,
    ) -> std::result::Result<Option<NacosStoredConfig>, String> {
        self.fetch_result.lock().clone()
    }

    async fn publish_config_cas(
        &self,
        data_id: &str,
        group: &str,
        content: String,
        cas_md5: String,
    ) -> std::result::Result<bool, String> {
        self.publish_calls.lock().push(PublishCall {
            data_id: data_id.to_string(),
            group: group.to_string(),
            content,
            cas_md5,
        });
        self.publish_result.lock().clone()
    }

    async fn add_listener(
        &self,
        _data_id: &str,
        _group: &str,
        _listener: Arc<dyn NacosConfigPushListener>,
    ) -> std::result::Result<u64, String> {
        let id = {
            let mut calls = self.listener_calls.lock();
            *calls += 1;
            *calls as u64
        };
        if self.hang_listener {
            std::future::pending::<()>().await;
        }
        self.listener_result.lock().clone().map(|()| id)
    }

    async fn remove_listener(
        &self,
        _data_id: &str,
        _group: &str,
        listener_id: u64,
    ) -> std::result::Result<(), String> {
        self.removed_listeners.lock().push(listener_id);
        Ok(())
    }
}

fn stored_config(content: &str, md5: &str) -> NacosStoredConfig {
    NacosStoredConfig {
        content: content.to_string(),
        md5: md5.to_string(),
    }
}

fn test_store(client: Arc<dyn NacosConfigClient>) -> NacosConfigStore {
    NacosConfigStore::with_client(client, "data-id".to_string(), "DEFAULT_GROUP".to_string())
}

fn test_source(client: Arc<dyn NacosConfigClient>) -> NacosChangeSource {
    NacosChangeSource {
        client,
        data_id: "data-id".to_string(),
        group: "DEFAULT_GROUP".to_string(),
        revision_clock: RevisionClock::new(),
    }
}

#[tokio::test]
async fn store_load_missing_config_returns_not_found() {
    let client = Arc::new(FakeNacosClient::new(Ok(None), Ok(false), Ok(())));
    let store = test_store(client);
    let error = match store.load_config().await {
        Ok(_) => panic!("缺失配置应返回 NotFound"),
        Err(error) => error,
    };
    assert!(matches!(error, StoreError::NotFound(_)));
}

#[tokio::test]
async fn store_modify_rejects_empty_md5_without_publishing() {
    let client = Arc::new(FakeNacosClient::new(
        Ok(Some(stored_config(VALID_DYNAMIC_YAML, "   "))),
        Ok(true),
        Ok(()),
    ));
    let store = test_store(client.clone());
    let error = match store.modify_all(Box::new(|_| Ok(()))).await {
        Ok(_) => panic!("空 MD5 不得执行无 CAS 发布"),
        Err(error) => error,
    };
    assert!(matches!(error, StoreError::Backend(_)));
    assert!(format!("{error}").contains("缺少 MD5"));
    assert!(
        client.publish_calls.lock().is_empty(),
        "缺少 MD5 时不得调用发布接口"
    );
}

#[tokio::test]
async fn store_modify_propagates_cas_conflict_and_success() {
    let conflict_client = Arc::new(FakeNacosClient::new(
        Ok(Some(stored_config(VALID_DYNAMIC_YAML, "md5-1"))),
        Ok(false),
        Ok(()),
    ));
    let conflict_store = test_store(conflict_client.clone());
    let error = match conflict_store
        .modify_all(Box::new(|config| {
            config
                .routes
                .push(RouteDefinition::new("cas-route", "lb://svc"));
            Ok(())
        }))
        .await
    {
        Ok(_) => panic!("CAS 返回 false 应映射为冲突"),
        Err(error) => error,
    };
    assert!(matches!(error, StoreError::Conflict(_)));
    {
        let calls = conflict_client.publish_calls.lock();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].cas_md5, "md5-1");
        assert_eq!(calls[0].data_id, "data-id");
        assert_eq!(calls[0].group, "DEFAULT_GROUP");
    }

    let success_client = Arc::new(FakeNacosClient::new(
        Ok(Some(stored_config(VALID_DYNAMIC_YAML, "md5-2"))),
        Ok(true),
        Ok(()),
    ));
    let success_store = test_store(success_client.clone());
    let updated = success_store
        .modify_all(Box::new(|config| {
            config
                .routes
                .push(RouteDefinition::new("cas-route", "lb://svc"));
            Ok(())
        }))
        .await
        .expect("CAS 发布成功应返回新快照");
    assert_eq!(updated.routes.len(), 1);
    assert!(updated.revision > 0, "发布成功应返回新的进程内修订号");
    {
        let calls = success_client.publish_calls.lock();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].cas_md5, "md5-2");
        assert!(calls[0].content.contains("cas-route"));
    }
}

#[tokio::test]
async fn source_start_failure_and_success_paths() {
    let failing_client = Arc::new(FakeNacosClient::new(
        Ok(Some(stored_config(VALID_DYNAMIC_YAML, "md5-1"))),
        Ok(true),
        Err("模拟监听注册失败".to_string()),
    ));
    let failing_source = test_source(failing_client);
    let error = match failing_source.start(ChangeEmitter::new()).await {
        Ok(_) => panic!("监听注册失败应返回错误"),
        Err(error) => error,
    };
    assert!(matches!(error, StoreError::Backend(_)));
    assert!(format!("{error}").contains("注册 Nacos 配置监听失败"));

    let client = Arc::new(FakeNacosClient::new(
        Ok(Some(stored_config(VALID_DYNAMIC_YAML, "md5-1"))),
        Ok(true),
        Ok(()),
    ));
    let source = test_source(client.clone());
    let subscription = source
        .start(ChangeEmitter::new())
        .await
        .expect("监听注册成功应返回订阅");
    assert_eq!(*client.listener_calls.lock(), 1);
    tokio::time::timeout(Duration::from_secs(1), subscription.shutdown())
        .await
        .expect("消费任务应优雅退出");
    assert_eq!(
        *client.removed_listeners.lock(),
        vec![1],
        "停机退出前必须注销已注册的 Nacos 监听器"
    );
}

#[tokio::test(start_paused = true)]
async fn source_start_times_out_when_listener_registration_hangs() {
    let client = Arc::new(
        FakeNacosClient::new(
            Ok(Some(stored_config(VALID_DYNAMIC_YAML, "md5-1"))),
            Ok(true),
            Ok(()),
        )
        .hanging_listener(),
    );
    let source = test_source(client);
    let task = tokio::spawn(async move { source.start(ChangeEmitter::new()).await });
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(NACOS_OP_TIMEOUT).await;
    let error = match task.await.expect("启动任务不应 panic") {
        Ok(_) => panic!("监听注册挂起超过超时上限应返回错误"),
        Err(error) => error,
    };
    assert!(matches!(error, StoreError::Backend(_)));
    assert!(format!("{error}").contains("注册 Nacos 配置监听超时"));
}

/// 纯单元测试(不连网):模拟 modify_all 的序列化路径
/// (闭包修改 → validate → yaml_serde::to_string → parse_dynamic_config),
/// 与 file.rs 的序列化路径对齐,验证序列化产物能被无损还原。
#[test]
fn test_modify_all_serialize_roundtrip() {
    let mut config = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![RouteDefinition::new("user-api", "lb://user-service")],
        ..Default::default()
    });
    // 模拟 modify_all 的修改闭包
    config
        .routes
        .push(RouteDefinition::new("order-api", "lb://order-service"));
    config.validate().expect("修改后配置应通过语义校验");

    let content = yaml_serde::to_string(&config).expect("序列化配置内容为 YAML 应成功");
    let restored = parse_dynamic_config(&content).expect("解析回读应成功");
    // DynamicConfig 未实现 PartialEq,用 Debug 全量对比(BTreeMap 按键序迭代,
    // 输出确定):任何字段的序列化/反序列化偏差都会在此暴露
    assert_eq!(
        format!("{restored:?}"),
        format!("{config:?}"),
        "序列化往返必须无损还原"
    );
}

/// 直接构造 DynamicConfig → 序列化 → 解析的纯单元测试(不连网)。
#[test]
fn test_construct_serialize_parse_roundtrip() {
    let config = DynamicConfig::from_runtime(RuntimeConfig {
        routes: vec![RouteDefinition {
            id: "user-api".to_string(),
            uri: "lb://user-service".to_string(),
            order: 0,
            predicates: Predicates {
                path: Some(vec!["/user/**".to_string()]),
                host: Some(vec!["api.example.com".to_string()]),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
            retry: None,
            static_mount: None,
            grpc_web: false,
        }],
        ..Default::default()
    });
    let yaml = yaml_serde::to_string(&config).expect("序列化应成功");
    let restored = parse_dynamic_config(&yaml).expect("解析应成功");
    // 同上:DynamicConfig 未实现 PartialEq,用 Debug 全量对比
    assert_eq!(
        format!("{restored:?}"),
        format!("{config:?}"),
        "构造 → 序列化 → 解析 往返必须无损"
    );
}

#[test]
fn test_parse_dynamic_config_valid() {
    let content = r#"
routes:
  - id: user-api
    uri: "lb://user-service"
    predicates:
      path:
        - "/user/**"
global_plugins: []
services: {}
"#;
    let cfg = parse_dynamic_config(content).expect("合法 YAML 应解析成功");
    assert_eq!(cfg.routes.len(), 1);
    assert_eq!(cfg.routes[0].id, "user-api");
}

#[test]
fn test_parse_dynamic_config_rejects_invalid() {
    let content = "routes: \"not-a-list\"\n";
    assert!(
        parse_dynamic_config(content).is_err(),
        "非法 YAML 应解析失败"
    );
}
