use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use galax_common::DynamicConfig;

use super::contracts::{ConfigModify, ConfigNotification, ConfigStore, diff_configs};

/// 配置仓库权威快照装饰器。
///
/// # 设计原理（Why）
/// 裸后端只负责持久化与提供外部变更信号，内存快照、差异计算和通知提交统一收敛到
/// 本装饰器：写操作返回后立即提交新快照并广播，外部变更则先重读后端最新内容再提交。
/// 这消除了三后端各自维护 `prev` 基线导致的“广播失败后永久漏维度”，也让控制台与
/// 数据面共享同一份只读快照。
///
/// # 权衡
/// 外部变更事件会多一次后端读取，配置变更属低频冷路径，以少量 I/O 换取强一致性。
/// `load_config()` 为避免暴露内部生命周期，仍返回配置值克隆；控制面热路径应优先使用
/// [`snapshot`](Self::snapshot) 的零深拷贝共享句柄。
pub struct CachedConfigStore {
    backend: Arc<dyn ConfigStore>,
    snapshot: Arc<ArcSwap<DynamicConfig>>,
    event_tx: broadcast::Sender<ConfigNotification>,
    commit_lock: tokio::sync::Mutex<()>,
    shutdown_token: CancellationToken,
    listener_task: Mutex<Option<JoinHandle<()>>>,
    last_backend_sequence: AtomicU64,
    revision: AtomicU64,
}

impl CachedConfigStore {
    /// 构造快照装饰器并启动外部变更监听。
    ///
    /// # Errors
    /// 后端的首次订阅或初始配置加载失败时返回错误，避免控制面在无权威快照的情况下启动。
    pub async fn new(backend: Arc<dyn ConfigStore>) -> Result<Arc<Self>> {
        let mut backend_rx = backend.subscribe().await?;
        let initial = backend.load_config().await?;
        let (event_tx, _) = broadcast::channel(64);
        let store = Arc::new(Self {
            backend,
            snapshot: Arc::new(ArcSwap::from_pointee(initial)),
            event_tx,
            commit_lock: tokio::sync::Mutex::new(()),
            shutdown_token: CancellationToken::new(),
            listener_task: Mutex::new(None),
            last_backend_sequence: AtomicU64::new(0),
            revision: AtomicU64::new(0),
        });
        store.start_listener(&mut backend_rx);
        Ok(store)
    }

    /// 返回底层持久化仓库引用。
    pub fn backend(&self) -> &Arc<dyn ConfigStore> {
        &self.backend
    }

    fn start_listener(self: &Arc<Self>, backend_rx: &mut broadcast::Receiver<ConfigNotification>) {
        let mut rx = backend_rx.resubscribe();
        let store = self.clone();
        let handle = tokio::spawn(async move {
            loop {
                let received = tokio::select! {
                    _ = store.shutdown_token.cancelled() => break,
                    received = rx.recv() => received,
                };
                match received {
                    Ok(notification) => {
                        let sequence = notification.sequence;
                        if sequence <= store.last_backend_sequence.load(Ordering::Acquire) {
                            continue;
                        }
                        store
                            .last_backend_sequence
                            .store(sequence, Ordering::Release);
                        if let Err(e) = store.reload_and_commit().await {
                            log::warn!(
                                "配置后端外部变更重载失败，保留当前权威快照 [sequence={}]: {:?}",
                                sequence,
                                e
                            );
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        log::warn!("配置后端通知落后 {} 批，从后端重载最新快照", skipped);
                        if let Err(e) = store.reload_and_commit().await {
                            log::warn!("配置后端落后恢复失败，保留当前权威快照: {:?}", e);
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            log::debug!("配置仓库权威快照监听任务已退出");
        });
        *self.listener_task.lock() = Some(handle);
    }

    async fn reload_and_commit(&self) -> Result<()> {
        let notif = {
            let _commit_guard = self.commit_lock.lock().await;
            let config = self
                .backend
                .load_config()
                .await
                .context("后端外部变更后重新加载配置失败")?;
            self.install_locked(Arc::new(config))
        };
        if let Some(notif) = notif {
            let _ = self.event_tx.send(notif);
        }
        Ok(())
    }

    /// 在持有提交锁时安装快照并构造广播通知（广播投递在锁外执行以缩小临界区）。
    fn install_locked(&self, config: Arc<DynamicConfig>) -> Option<ConfigNotification> {
        let previous = self.snapshot.load_full();
        let (mask, discovery) = diff_configs(&previous, &config);
        if mask.is_empty() && discovery.is_empty() {
            return None;
        }
        self.snapshot.store(config.clone());
        let sequence = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        Some(ConfigNotification {
            sequence,
            config,
            mask,
            discovery,
        })
    }
}

impl CachedConfigStore {
    async fn commit_modify(&self, modify: ConfigModify<'_>) -> Result<Arc<DynamicConfig>> {
        let (updated, notif) = {
            let _commit_guard = self.commit_lock.lock().await;
            let updated = self.backend.modify_all_snapshot(modify).await?;
            let notif = self.install_locked(updated.clone());
            (updated, notif)
        };
        if let Some(notif) = notif {
            let _ = self.event_tx.send(notif);
        }
        Ok(updated)
    }
}

impl Drop for CachedConfigStore {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.listener_task.lock().take() {
            handle.abort();
        }
    }
}

#[async_trait::async_trait]
impl ConfigStore for CachedConfigStore {
    async fn load_config(&self) -> Result<DynamicConfig> {
        Ok((*self.snapshot.load_full()).clone())
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> Result<()> {
        self.commit_modify(modify).await.map(|_| ())
    }

    async fn modify_all_snapshot(&self, modify: ConfigModify<'_>) -> Result<Arc<DynamicConfig>> {
        self.commit_modify(modify).await
    }

    async fn subscribe(&self) -> Result<broadcast::Receiver<ConfigNotification>> {
        Ok(self.event_tx.subscribe())
    }

    fn snapshot(&self) -> Option<Arc<DynamicConfig>> {
        Some(self.snapshot.load_full())
    }

    fn shutdown(&self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.listener_task.lock().take() {
            handle.abort();
        }
        self.backend.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use galax_common::RouteDefinition;

    #[derive(Default)]
    struct MemoryStore {
        config: Mutex<DynamicConfig>,
        event_tx: Mutex<Option<broadcast::Sender<ConfigNotification>>>,
        shutdown: AtomicBool,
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
        async fn load_config(&self) -> Result<DynamicConfig> {
            Ok(self.config.lock().clone())
        }

        async fn modify_all_snapshot(
            &self,
            modify: ConfigModify<'_>,
        ) -> Result<Arc<DynamicConfig>> {
            let mut config = self.config.lock();
            modify(&mut config)?;
            config
                .validate()
                .map_err(super::super::map_validation_error)?;
            Ok(Arc::new(config.clone()))
        }

        async fn subscribe(&self) -> Result<broadcast::Receiver<ConfigNotification>> {
            Ok(self.sender().subscribe())
        }

        fn shutdown(&self) {
            self.shutdown.store(true, Ordering::Release);
        }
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
                sequence: 1,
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
}
