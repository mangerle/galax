use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use crate::store::StoreError;
use galax_model::RouteDefinition;

#[derive(Default)]
struct MemoryStore {
    config: Mutex<DynamicConfig>,
    event_tx: Mutex<Option<broadcast::Sender<ConfigChange>>>,
    shutdown: AtomicBool,
    load_failures_remaining: AtomicUsize,
}

impl MemoryStore {
    fn sender(&self) -> broadcast::Sender<ConfigChange> {
        let mut guard = self.event_tx.lock();
        guard
            .get_or_insert_with(|| {
                let (tx, _) = broadcast::channel(8);
                tx
            })
            .clone()
    }
}

#[async_trait::async_trait]
impl ConfigStore for MemoryStore {
    async fn load_config(&self) -> ConfigStoreResult<DynamicConfig> {
        if self
            .load_failures_remaining
            .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(StoreError::Backend("测试注入的配置加载失败".to_string()));
        }
        Ok(self.config.lock().clone())
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> ConfigStoreResult<Arc<DynamicConfig>> {
        let mut config = self.config.lock();
        modify(&mut config).map_err(|error| StoreError::from_anyhow("测试配置修改", error))?;
        config
            .validate()
            .map_err(super::super::map_validation_error)?;
        Ok(Arc::new(config.clone()))
    }

    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigChange>> {
        Ok(self.sender().subscribe())
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

#[tokio::test]
async fn invalidated_backend_reload_retries_until_snapshot_committed() {
    let backend = Arc::new(MemoryStore::default());
    let sender = backend.sender();
    let store = CachedConfigStore::new(backend.clone())
        .await
        .expect("构造快照仓库");

    {
        let mut config = backend.config.lock();
        config
            .routes
            .push(RouteDefinition::new("retry-route", "lb://retry-svc"));
    }
    backend.load_failures_remaining.store(1, Ordering::Release);
    sender
        .send(ConfigChange::Invalidated)
        .expect("发送失效事件");

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        store.snapshot().routes.is_empty(),
        "首次重载失败时不得提前提交新快照"
    );

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if store.snapshot().routes.len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("退避重试后应成功提交快照");
    assert_eq!(store.current_local_revision(), 1);
}

#[tokio::test]
async fn write_commits_snapshot_and_notification_immediately() {
    let backend = Arc::new(MemoryStore::default());
    let store = CachedConfigStore::new(backend).await.expect("构造快照仓库");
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
}

#[tokio::test]
async fn invalidated_backend_event_reloads_authoritative_latest_config() {
    let backend = Arc::new(MemoryStore::default());
    let sender = backend.sender();
    let store = CachedConfigStore::new(backend.clone())
        .await
        .expect("构造快照仓库");
    let mut rx = store.subscribe().await.expect("订阅事件");

    backend
        .config
        .lock()
        .routes
        .push(RouteDefinition::new("r-external", "lb://svc"));
    sender
        .send(ConfigChange::Invalidated)
        .expect("发送失效事件");

    let notification = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("应在超时内收到重载通知")
        .expect("广播通道应保持打开");
    assert_eq!(notification.config.routes.len(), 1);
    assert_eq!(store.snapshot().routes.len(), 1);
}

#[tokio::test]
async fn shutdown_propagates_to_backend() {
    let backend = Arc::new(MemoryStore::default());
    let store = CachedConfigStore::new(backend.clone())
        .await
        .expect("构造快照仓库");
    store.shutdown();
    assert!(backend.shutdown.load(Ordering::Acquire));
}
