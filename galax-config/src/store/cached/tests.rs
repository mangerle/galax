use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use crate::store::StoreError;
use galax_model::RouteDefinition;

#[derive(Default)]
struct MemoryStore {
    config: Mutex<DynamicConfig>,
    event_tx: Mutex<Option<broadcast::Sender<ConfigNotification>>>,
    shutdown: AtomicBool,
    load_failures_remaining: AtomicUsize,
}

impl MemoryStore {
    fn sender(&self) -> broadcast::Sender<ConfigNotification> {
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

    async fn modify_all_snapshot(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        let mut config = self.config.lock();
        modify(&mut config).map_err(|error| StoreError::from_anyhow("测试配置修改", error))?;
        config
            .validate()
            .map_err(super::super::map_validation_error)?;
        Ok(Arc::new(config.clone()))
    }

    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>> {
        Ok(self.sender().subscribe())
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

#[tokio::test]
async fn failed_backend_reload_retries_without_advancing_revision() {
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
        .send(ConfigNotification {
            local_revision: 7,
            config: Arc::new(DynamicConfig::default()),
            mask: super::super::ChangeMask::FULL_RELOAD,
            discovery: Default::default(),
        })
        .expect("发送变更事件");

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        store.last_backend_revision.load(Ordering::Acquire),
        0,
        "加载失败时不得提前推进后端修订号"
    );

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if store
                .snapshot()
                .is_some_and(|config| config.routes.len() == 1)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("重试应在退避后成功提交快照");
    assert_eq!(
        store.last_backend_revision.load(Ordering::Acquire),
        7,
        "只有成功提交后才能推进修订号"
    );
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
    let snapshot = store.snapshot().expect("权威快照");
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
async fn stale_backend_event_reloads_authoritative_latest_config() {
    let backend = Arc::new(MemoryStore::default());
    let sender = backend.sender();
    let store = CachedConfigStore::new(backend.clone())
        .await
        .expect("构造快照仓库");
    store
        .modify_all(Box::new(|config| {
            config
                .routes
                .push(RouteDefinition::new("r-new", "lb://svc"));
            Ok(())
        }))
        .await
        .expect("写入成功");

    sender
        .send(ConfigNotification {
            local_revision: 1,
            config: Arc::new(DynamicConfig::default()),
            mask: super::super::ChangeMask::FULL_RELOAD,
            discovery: Default::default(),
        })
        .expect("发送旧事件");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if store.snapshot().is_some_and(|cfg| cfg.routes.len() == 1) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("旧事件不得覆盖权威快照");
}
