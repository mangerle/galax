use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio_util::sync::CancellationToken;

use crate::store::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
use crate::store::{ConfigBackend, StoreError};
use galax_model::RouteDefinition;

#[derive(Default)]
struct MemoryStore {
    config: Mutex<DynamicConfig>,
    load_failures_remaining: AtomicUsize,
}

#[async_trait::async_trait]
impl ConfigBackend for MemoryStore {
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
        Ok(ChangeSubscription::new(shutdown, task))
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

#[tokio::test]
async fn invalidated_backend_reload_retries_until_snapshot_committed() {
    let backend = Arc::new(MemoryStore::default());
    let source = Arc::new(ManualChangeSource::default());
    let store = new_store(backend.clone(), source.clone()).await;

    backend
        .config
        .lock()
        .routes
        .push(RouteDefinition::new("retry-route", "lb://retry-svc"));
    backend.load_failures_remaining.store(1, Ordering::Release);
    source.emitter().emit_invalidated();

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
    source.emitter().emit_invalidated();

    let notification = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("应在超时内收到重载通知")
        .expect("广播通道应保持打开");
    assert_eq!(notification.config.routes.len(), 1);
    assert_eq!(store.snapshot().routes.len(), 1);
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
