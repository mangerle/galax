use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio_util::sync::CancellationToken;

use crate::store::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
use crate::store::{ConfigBackend, StoreError, VersionedConfig};
use galax_model::{RouteDefinition, ServiceConfig};

/// 用于确定性阻塞后端 I/O 的测试闸门。
struct IoGate {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl IoGate {
    fn new() -> Self {
        Self {
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        }
    }
}

#[derive(Default)]
struct MemoryStore {
    config: Mutex<DynamicConfig>,
    revision: AtomicU64,
    load_failures_remaining: AtomicUsize,
    load_gate: Mutex<Option<Arc<IoGate>>>,
    modify_gate: Mutex<Option<Arc<IoGate>>>,
}

#[async_trait::async_trait]
impl ConfigBackend for MemoryStore {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        let mut current = self.load_failures_remaining.load(Ordering::Acquire);
        while let Some(next) = current.checked_sub(1) {
            match self.load_failures_remaining.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Err(StoreError::Backend("测试注入的配置加载失败".to_string())),
                Err(actual) => current = actual,
            }
        }
        let gate = self.load_gate.lock().take();
        if let Some(gate) = gate {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        let config = self.config.lock().clone();
        let revision = self.revision.load(Ordering::Acquire);
        Ok(VersionedConfig::new(config, revision))
    }

    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        let gate = self.modify_gate.lock().take();
        if let Some(gate) = gate {
            gate.started.notify_one();
            gate.release.notified().await;
        }
        let mut config = self.config.lock();
        modify(&mut config).map_err(|error| StoreError::from_anyhow("测试配置修改", error))?;
        config
            .validate()
            .map_err(super::super::map_validation_error)?;
        let revision = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(VersionedConfig::new(config.clone(), revision))
    }
}

/// 串行化回归用后端：首笔修改完成写入后暂停，用于确定性构造“后台写入已完成但
/// 快照提交尚未发生”的并发交错窗口。
struct OrderedModifyBackend {
    config: Mutex<DynamicConfig>,
    revision: AtomicU64,
    entered: AtomicUsize,
    first_modify_gate: Arc<IoGate>,
    second_entered: tokio::sync::Notify,
}

impl OrderedModifyBackend {
    fn new() -> Self {
        Self {
            config: Mutex::new(DynamicConfig::default()),
            revision: AtomicU64::new(0),
            entered: AtomicUsize::new(0),
            first_modify_gate: Arc::new(IoGate::new()),
            second_entered: tokio::sync::Notify::new(),
        }
    }
}

#[async_trait::async_trait]
impl ConfigBackend for OrderedModifyBackend {
    async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
        let config = self.config.lock().clone();
        let revision = self.revision.load(Ordering::Acquire);
        Ok(VersionedConfig::new(config, revision))
    }

    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<VersionedConfig> {
        let call_index = self.entered.fetch_add(1, Ordering::AcqRel) + 1;
        if call_index == 2 {
            self.second_entered.notify_one();
        }
        let updated = {
            let mut config = self.config.lock();
            modify(&mut config).map_err(|error| StoreError::from_anyhow("测试配置修改", error))?;
            config
                .validate()
                .map_err(super::super::map_validation_error)?;
            let revision = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
            VersionedConfig::new(config.clone(), revision)
        };
        if call_index == 1 {
            self.first_modify_gate.started.notify_one();
            self.first_modify_gate.release.notified().await;
        }
        Ok(updated)
    }
}

#[derive(Default)]
struct ManualChangeSource {
    emitter: Mutex<Option<ChangeEmitter>>,
    shutdown: Mutex<Option<CancellationToken>>,
}

impl ManualChangeSource {
    fn emitter(&self) -> ChangeEmitter {
        self.emitter
            .lock()
            .clone()
            .expect("变更源应已启动并保存 emitter")
    }

    fn shutdown_token(&self) -> CancellationToken {
        self.shutdown
            .lock()
            .clone()
            .expect("变更源应已启动并保存取消令牌")
    }
}

#[async_trait::async_trait]
impl ConfigChangeSource for ManualChangeSource {
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
        *self.emitter.lock() = Some(emitter);
        let shutdown = CancellationToken::new();
        *self.shutdown.lock() = Some(shutdown.clone());
        let task = tokio::spawn(async {});
        Ok(ChangeSubscription::new("测试配置变更源", shutdown, task))
    }
}

async fn new_store(
    backend: Arc<MemoryStore>,
    source: Arc<ManualChangeSource>,
) -> Arc<CachedConfigStore> {
    CachedConfigStore::new(backend, source)
        .await
        .expect("构造快照仓库")
}

#[tokio::test(start_paused = true)]
async fn invalidated_backend_reload_retries_until_snapshot_committed() {
    let backend = Arc::new(MemoryStore::default());
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend.clone(), source.clone()).await;

    backend
        .config
        .lock()
        .routes
        .push(RouteDefinition::new("retry-route", "lb://retry-svc"));
    backend.revision.fetch_add(1, Ordering::AcqRel);
    backend.load_failures_remaining.store(1, Ordering::Release);
    source.emitter().emit_invalidated();

    tokio::time::timeout(Duration::from_secs(3), async {
        while backend.load_failures_remaining.load(Ordering::Acquire) != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("首次重载失败应被监听任务消费");
    assert!(
        store.snapshot().routes.is_empty(),
        "首次重载失败时不得提前提交新快照"
    );

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if store.snapshot().routes.len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("退避重试后应成功提交快照");
    assert_eq!(store.current_local_revision(), 1);
}

#[tokio::test]
async fn modify_all_with_mask_emits_declared_mask_and_discovery_diff() {
    let backend = Arc::new(MemoryStore::default());
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend, source).await;
    let mut rx = store.subscribe().await.expect("订阅事件");

    store
        .modify_all_with_mask(
            super::super::ChangeMask::ROUTES,
            Box::new(|config| {
                config
                    .routes
                    .push(RouteDefinition::new("r-mask", "lb://svc"));
                Ok(())
            }),
        )
        .await
        .expect("带掩码写入应成功");
    let notification = rx.recv().await.expect("写后通知");
    assert_eq!(notification.mask, super::super::ChangeMask::ROUTES);

    store
        .modify_all_with_mask(
            super::super::ChangeMask::DISCOVERY,
            Box::new(|config| {
                config.discovery_sources = vec![galax_model::DiscoveryConfig::Static {
                    id: "src-1".to_string(),
                    enabled: true,
                    services: std::collections::HashMap::from([(
                        "svc".to_string(),
                        vec![galax_model::ServiceInstance {
                            instance_id: "inst-1".to_string(),
                            service_name: "svc".to_string(),
                            ip: "127.0.0.1".to_string(),
                            port: 8080,
                            weight: 100,
                            metadata: std::collections::HashMap::new(),
                            sni_host: None,
                        }],
                    )]),
                }];
                Ok(())
            }),
        )
        .await
        .expect("带发现掩码写入应成功");
    let notification = rx.recv().await.expect("发现源写后通知");
    assert!(
        notification
            .mask
            .contains(super::super::ChangeMask::DISCOVERY)
    );
    assert_eq!(notification.discovery.upserted.len(), 1);
    assert_eq!(notification.discovery.upserted[0].id(), "src-1");
}

#[tokio::test]
async fn modify_all_with_mask_empty_falls_back_to_full_diff() {
    let backend = Arc::new(MemoryStore::default());
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend, source).await;
    let mut rx = store.subscribe().await.expect("订阅事件");

    store
        .modify_all_with_mask(
            super::super::ChangeMask::EMPTY,
            Box::new(|config| {
                config
                    .routes
                    .push(RouteDefinition::new("r-empty-mask", "lb://svc"));
                Ok(())
            }),
        )
        .await
        .expect("空掩码写入应按全量 diff 正常提交");
    let notification = rx.recv().await.expect("写后通知");
    assert!(notification.mask.contains(super::super::ChangeMask::ROUTES));
    assert_eq!(store.snapshot().routes.len(), 1);
    assert_eq!(store.current_local_revision(), 1);
}

#[tokio::test]
async fn concurrent_declared_mask_writes_keep_all_dimension_notifications() {
    let backend = Arc::new(OrderedModifyBackend::new());
    let source = Arc::new(ManualChangeSource::default());
    let store = CachedConfigStore::new(backend.clone(), source)
        .await
        .expect("构造快照仓库");
    let mut rx = store.subscribe().await.expect("订阅事件");

    let route_store = store.clone();
    let route_task = tokio::spawn(async move {
        route_store
            .modify_all_with_mask(
                super::super::ChangeMask::ROUTES,
                Box::new(|config| {
                    config
                        .routes
                        .push(RouteDefinition::new("route-concurrent", "lb://svc"));
                    Ok(())
                }),
            )
            .await
    });
    backend.first_modify_gate.started.notified().await;

    let service_store = store.clone();
    let service_task = tokio::spawn(async move {
        service_store
            .modify_all_with_mask(
                super::super::ChangeMask::SERVICES,
                Box::new(|config| {
                    config
                        .services
                        .insert("svc-concurrent".to_string(), ServiceConfig::default());
                    Ok(())
                }),
            )
            .await
    });

    // 若写路径未串行化，后发起的服务写会先进入后端并先完成提交；串行化后其必须等待首笔写完成。
    let service_entered_first = tokio::time::timeout(
        Duration::from_millis(100),
        backend.second_entered.notified(),
    )
    .await
    .is_ok();
    if service_entered_first {
        service_task
            .await
            .expect("服务写任务不应 panic")
            .expect("服务写应成功");
        backend.first_modify_gate.release.notify_one();
        route_task
            .await
            .expect("路由写任务不应 panic")
            .expect("路由写应成功");
    } else {
        backend.first_modify_gate.release.notify_one();
        route_task
            .await
            .expect("路由写任务不应 panic")
            .expect("路由写应成功");
        service_task
            .await
            .expect("服务写任务不应 panic")
            .expect("服务写应成功");
    }

    let mut masks = super::super::ChangeMask::EMPTY;
    loop {
        match rx.try_recv() {
            Ok(notification) => masks |= notification.mask,
            Err(
                tokio::sync::broadcast::error::TryRecvError::Empty
                | tokio::sync::broadcast::error::TryRecvError::Closed,
            ) => break,
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                panic!("通知通道不应落后，实际落后 {skipped} 批")
            }
        }
    }
    assert!(
        masks.contains(super::super::ChangeMask::ROUTES),
        "并发写后不得遗漏路由维度通知，实际掩码: {}",
        masks.summary()
    );
    assert!(
        masks.contains(super::super::ChangeMask::SERVICES),
        "并发写后不得遗漏服务维度通知，实际掩码: {}",
        masks.summary()
    );
    let snapshot = store.snapshot();
    assert!(
        snapshot
            .routes
            .iter()
            .any(|route| route.id == "route-concurrent")
    );
    assert!(snapshot.services.contains_key("svc-concurrent"));
    assert_eq!(
        store.current_local_revision(),
        2,
        "两笔本地写应各自产生一次快照提交"
    );
}

#[tokio::test]
async fn write_commits_snapshot_and_notification_immediately() {
    let backend = Arc::new(MemoryStore::default());
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend, source).await;
    let mut rx = store.subscribe().await.expect("订阅事件");
    store
        .modify_all(Box::new(|config| {
            config.routes.push(RouteDefinition::new("r1", "lb://svc"));
            Ok(())
        }))
        .await
        .expect("写入成功");
    let snapshot = store.snapshot();
    assert_eq!(snapshot.routes.len(), 1);
    let notification = rx.recv().await.expect("写后通知");
    assert!(notification.mask.contains(super::super::ChangeMask::ROUTES));
    assert_eq!(notification.config.routes.len(), 1);
    assert_eq!(
        store.current_local_revision(),
        1,
        "写入成功后应暴露权威修订号"
    );
    store.metrics.last_success_timestamp.set(0);
    store
        .modify_all(Box::new(|config| {
            config.routes[0] = RouteDefinition::new("r1", "lb://svc-v2");
            Ok(())
        }))
        .await
        .expect("二次写入成功");
    assert!(
        store.metrics.last_success_timestamp.get() > 0,
        "本地写提交成功后应刷新最近成功提交时间指标"
    );
}

#[tokio::test]
async fn invalidated_backend_event_reloads_authoritative_latest_config() {
    let backend = Arc::new(MemoryStore::default());
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend.clone(), source.clone()).await;
    let mut rx = store.subscribe().await.expect("订阅事件");

    backend
        .config
        .lock()
        .routes
        .push(RouteDefinition::new("r-external", "lb://svc"));
    backend.revision.fetch_add(1, Ordering::AcqRel);
    source.emitter().emit_invalidated();

    let notification = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("应在超时内收到重载通知")
        .expect("广播通道应保持打开");
    assert_eq!(notification.config.routes.len(), 1);
    assert_eq!(store.snapshot().routes.len(), 1);
}

#[tokio::test]
async fn stale_external_snapshot_cannot_overwrite_newer_state() {
    let backend = Arc::new(MemoryStore::default());
    backend
        .config
        .lock()
        .routes
        .push(RouteDefinition::new("initial-new", "lb://new"));
    backend.revision.store(5, Ordering::Release);
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend, source.clone()).await;
    let applied = store.applied_revision.load(Ordering::Acquire);
    assert_eq!(applied, 5, "初始快照安装后应记录其后端修订号");
    store.metrics.last_success_timestamp.set(123);
    let stale_before = store.metrics.stale_snapshots.get();

    let mut stale = DynamicConfig::default();
    stale
        .routes
        .push(RouteDefinition::new("stale-old", "lb://old"));
    source
        .emitter()
        .emit_versioned(VersionedConfig::new(stale, 3));
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.metrics.stale_snapshots.get() < stale_before + 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("旧快照应被监听任务处理并记录陈旧指标");
    assert_eq!(
        store.snapshot().routes[0].id,
        "initial-new",
        "修订号更小的晚到旧快照必须被拒绝"
    );
    assert_eq!(
        store.current_local_revision(),
        0,
        "被拒绝的旧快照不得产生通知修订号"
    );
    assert_eq!(store.applied_revision.load(Ordering::Acquire), 5);
    assert_eq!(
        store.metrics.stale_snapshots.get(),
        stale_before + 1,
        "旧快照被丢弃应累计到 stale_snapshots 指标"
    );
    assert_eq!(
        store.metrics.last_success_timestamp.get(),
        123,
        "旧快照被丢弃不得刷新最近成功提交时间"
    );

    let mut newer = DynamicConfig::default();
    newer
        .routes
        .push(RouteDefinition::new("newer", "lb://newer"));
    source
        .emitter()
        .emit_versioned(VersionedConfig::new(newer, 6));
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if store.snapshot().routes[0].id == "newer" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("修订号更高的快照应正常提交");
    assert_eq!(store.applied_revision.load(Ordering::Acquire), 6);

    // 相同修订号但内容不同的异常事件同样不得覆盖已安装快照。
    let mut same_revision = DynamicConfig::default();
    same_revision
        .routes
        .push(RouteDefinition::new("same-rev-other", "lb://other"));
    let stale_after_same_rev = store.metrics.stale_snapshots.get();
    source
        .emitter()
        .emit_versioned(VersionedConfig::new(same_revision, 6));
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.metrics.stale_snapshots.get() < stale_after_same_rev + 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("相同修订号的异常事件应被监听任务拒绝并记录陈旧指标");
    assert_eq!(store.snapshot().routes[0].id, "newer");
}

#[tokio::test]
async fn backend_io_does_not_hold_snapshot_commit_lock() {
    let backend = Arc::new(MemoryStore::default());
    backend.revision.store(1, Ordering::Release);
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend.clone(), source.clone()).await;

    let modify_gate = Arc::new(IoGate::new());
    *backend.modify_gate.lock() = Some(modify_gate.clone());
    let modifying_store = store.clone();
    let modify_task = tokio::spawn(async move {
        modifying_store
            .modify_all(Box::new(|config| {
                config
                    .routes
                    .push(RouteDefinition::new("local-write", "lb://local"));
                Ok(())
            }))
            .await
    });
    modify_gate.started.notified().await;

    // 慢写进行期间，外部快照必须能够立即进入短临界区完成安装。
    let mut external = DynamicConfig::default();
    external
        .routes
        .push(RouteDefinition::new("external-new", "lb://external"));
    source
        .emitter()
        .emit_versioned(VersionedConfig::new(external, 5));
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if store
                .snapshot()
                .routes
                .first()
                .map(|route| route.id.as_str())
                == Some("external-new")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("后端写 I/O 进行期间外部快照不应被提交锁阻塞");

    modify_gate.release.notify_one();
    modify_task
        .await
        .expect("写任务不应 panic")
        .expect("写操作应返回成功");
    assert_eq!(
        store.snapshot().routes[0].id,
        "external-new",
        "晚到的较旧写入结果不得覆盖已安装的新外部快照"
    );
    assert_eq!(store.applied_revision.load(Ordering::Acquire), 5);
}

#[tokio::test]
async fn reload_io_does_not_hold_snapshot_commit_lock() {
    let backend = Arc::new(MemoryStore::default());
    backend.revision.store(1, Ordering::Release);
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend.clone(), source.clone()).await;

    backend
        .config
        .lock()
        .routes
        .push(RouteDefinition::new("backend-reload", "lb://backend"));
    backend.revision.store(2, Ordering::Release);
    let load_gate = Arc::new(IoGate::new());
    *backend.load_gate.lock() = Some(load_gate.clone());
    let reload_store = store.clone();
    let reload_task = tokio::spawn(async move { reload_store.reload_pending().await });
    load_gate.started.notified().await;

    // 后端重载 I/O 尚未返回时，外部新快照仍应立即提交。
    let mut newer = DynamicConfig::default();
    newer
        .routes
        .push(RouteDefinition::new("external-newer", "lb://newer"));
    source
        .emitter()
        .emit_versioned(VersionedConfig::new(newer, 3));
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if store
                .snapshot()
                .routes
                .first()
                .map(|route| route.id.as_str())
                == Some("external-newer")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("后端重载 I/O 进行期间外部快照不应被提交锁阻塞");

    load_gate.release.notify_one();
    reload_task
        .await
        .expect("重载任务不应 panic")
        .expect("重载应返回成功");
    assert_eq!(
        store.snapshot().routes[0].id,
        "external-newer",
        "晚到的较旧重载结果不得覆盖已安装的新外部快照"
    );
    assert_eq!(store.applied_revision.load(Ordering::Acquire), 3);
}

#[tokio::test]
async fn shutdown_cancels_change_source_subscription() {
    let backend = Arc::new(MemoryStore::default());
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend, source.clone()).await;
    let token = source.shutdown_token();
    store.shutdown();
    assert!(token.is_cancelled(), "快照仓库停机应级联取消变更源后台任务");
}

struct ImmediatePushSource {
    config: DynamicConfig,
    revision: ConfigRevision,
}

#[async_trait::async_trait]
impl ConfigChangeSource for ImmediatePushSource {
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
        emitter.emit_versioned(VersionedConfig::new(self.config.clone(), self.revision));
        let task = tokio::spawn(async {});
        Ok(ChangeSubscription::new(
            "启动窗口推送测试源",
            CancellationToken::new(),
            task,
        ))
    }
}

#[tokio::test]
async fn startup_window_push_event_is_not_dropped() {
    let backend = Arc::new(MemoryStore::default());
    backend.revision.store(1, Ordering::Release);
    let mut pushed = DynamicConfig::default();
    pushed.routes.push(RouteDefinition::new(
        "from-startup-window",
        "http://127.0.0.1:8080",
    ));
    let source = Arc::new(ImmediatePushSource {
        config: pushed,
        revision: 2,
    });
    let store = CachedConfigStore::new(backend, source)
        .await
        .expect("构造权威快照仓库应成功");

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if store
                .snapshot()
                .routes
                .first()
                .map(|route| route.id.as_str())
                == Some("from-startup-window")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("启动窗口期内推送的配置变更事件不得被 resubscribe 丢弃");
    assert_eq!(store.applied_revision.load(Ordering::Acquire), 2);
}

#[tokio::test]
async fn dropped_store_releases_listener_task_without_arc_cycle() {
    let path = std::env::temp_dir().join(format!(
        "galax-cached-drop-test-{}.yaml",
        std::process::id()
    ));
    std::fs::write(&path, "{}\n").expect("配置写入成功");
    let backend = std::sync::Arc::new(
        crate::store::FileConfigStore::new(path.clone()).expect("文件配置仓库应创建成功"),
    );
    let source = backend.change_source();
    let store = CachedConfigStore::new(backend, std::sync::Arc::new(source))
        .await
        .expect("构造缓存仓库应成功");
    let weak = std::sync::Arc::downgrade(&store);
    drop(store);
    assert!(
        weak.upgrade().is_none(),
        "监听任务不得持有 CachedConfigStore 强引用形成引用环"
    );
    let _ = std::fs::remove_file(&path);
}
