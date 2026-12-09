use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use prometheus::{IntCounter, IntGauge, register_int_counter, register_int_gauge};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use galax_common::DynamicConfig;

use super::contracts::{
    ConfigModify, ConfigNotification, ConfigStore, ConfigStoreResult, diff_configs,
};

/// 配置仓库外部变更重载失败累计次数。
static CONFIG_STORE_RELOAD_FAILURES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_config_store_reload_failures_total",
        "配置仓库外部变更重载失败累计次数"
    )
    .expect("注册 galax_config_store_reload_failures_total 指标失败")
});

/// 配置仓库外部变更重试累计次数。
static CONFIG_STORE_RELOAD_RETRIES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "galax_config_store_reload_retries_total",
        "配置仓库外部变更重载重试累计次数"
    )
    .expect("注册 galax_config_store_reload_retries_total 指标失败")
});

/// 配置仓库连续重载失败次数。
static CONFIG_STORE_CONSECUTIVE_FAILURES: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "galax_config_store_consecutive_failures",
        "配置仓库当前连续重载失败次数"
    )
    .expect("注册 galax_config_store_consecutive_failures 指标失败")
});

/// 配置仓库最近一次成功提交的 Unix 秒时间戳。
static CONFIG_STORE_LAST_SUCCESS_TIMESTAMP: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "galax_config_store_last_success_timestamp_seconds",
        "配置仓库最近一次成功提交的 Unix 秒时间戳"
    )
    .expect("注册 galax_config_store_last_success_timestamp_seconds 指标失败")
});

/// 尚未成功提交的外部变更。
struct PendingReload {
    /// 已知事件序号；落后恢复路径可能只有最新快照而没有事件序号。
    sequence: Option<u64>,
}

fn next_retry_delay(current: Duration) -> Duration {
    (current * 2).min(Duration::from_secs(30))
}

fn record_reload_failure() {
    CONFIG_STORE_RELOAD_FAILURES.inc();
    CONFIG_STORE_CONSECUTIVE_FAILURES.inc();
}

fn record_reload_success() {
    CONFIG_STORE_CONSECUTIVE_FAILURES.set(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    CONFIG_STORE_LAST_SUCCESS_TIMESTAMP.set(now);
}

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
            let mut pending_reload: Option<PendingReload> = None;
            let mut retry_delay = Duration::from_secs(1);

            loop {
                let received = tokio::select! {
                    _ = store.shutdown_token.cancelled() => break,
                    _ = tokio::time::sleep(retry_delay), if pending_reload.is_some() => {
                        CONFIG_STORE_RELOAD_RETRIES.inc();
                        let pending = pending_reload
                            .as_ref()
                            .and_then(|pending| pending.sequence);
                        match store.reload_pending(pending).await {
                            Ok(()) => {
                                pending_reload = None;
                                retry_delay = Duration::from_secs(1);
                            }
                            Err(e) => {
                                record_reload_failure();
                                retry_delay = next_retry_delay(retry_delay);
                                log::warn!(
                                    "配置仓库外部变更重试失败，继续保留旧快照并退避 [pending_sequence={:?}, next_retry={}s]: {:?}",
                                    pending,
                                    retry_delay.as_secs(),
                                    e
                                );
                            }
                        }
                        continue;
                    }
                    received = rx.recv() => received,
                };
                match received {
                    Ok(notification) => {
                        let sequence = notification.sequence;
                        if sequence <= store.last_backend_sequence.load(Ordering::Acquire) {
                            continue;
                        }
                        if pending_reload
                            .as_ref()
                            .and_then(|pending| pending.sequence)
                            .is_some_and(|pending| sequence < pending)
                        {
                            continue;
                        }
                        pending_reload = Some(PendingReload {
                            sequence: Some(sequence),
                        });
                        match store.reload_pending(Some(sequence)).await {
                            Ok(()) => {
                                pending_reload = None;
                                retry_delay = Duration::from_secs(1);
                            }
                            Err(e) => {
                                record_reload_failure();
                                retry_delay = next_retry_delay(Duration::from_secs(1));
                                log::warn!(
                                    "配置后端外部变更重载失败，保留当前权威快照并进入重试 [sequence={}, next_retry={}s]: {:?}",
                                    sequence,
                                    retry_delay.as_secs(),
                                    e
                                );
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        log::warn!("配置后端通知落后 {} 批，从后端重载最新快照", skipped);
                        let pending = pending_reload.as_ref().and_then(|pending| pending.sequence);
                        pending_reload = Some(PendingReload { sequence: pending });
                        match store.reload_pending(pending).await {
                            Ok(()) => {
                                pending_reload = None;
                                retry_delay = Duration::from_secs(1);
                            }
                            Err(e) => {
                                record_reload_failure();
                                retry_delay = next_retry_delay(Duration::from_secs(1));
                                log::warn!(
                                    "配置后端落后恢复失败，保留当前权威快照并进入重试 [next_retry={}s]: {:?}",
                                    retry_delay.as_secs(),
                                    e
                                );
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            log::debug!("配置仓库权威快照监听任务已退出");
        });
        *self.listener_task.lock() = Some(handle);
    }

    /// 重载尚未提交的外部变更；只有成功安装快照后才推进后端事件序号。
    async fn reload_pending(&self, sequence: Option<u64>) -> ConfigStoreResult<()> {
        match sequence {
            Some(sequence) => {
                self.reload_and_commit().await?;
                self.last_backend_sequence
                    .store(sequence, Ordering::Release);
            }
            None => self.reload_and_commit().await?,
        }
        record_reload_success();
        Ok(())
    }

    async fn reload_and_commit(&self) -> ConfigStoreResult<()> {
        let notif = {
            let _commit_guard = self.commit_lock.lock().await;
            let config = self.backend.load_config().await?;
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
    async fn commit_modify(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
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
    async fn load_config(&self) -> ConfigStoreResult<DynamicConfig> {
        Ok((*self.snapshot.load_full()).clone())
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> ConfigStoreResult<()> {
        self.commit_modify(modify).await.map(|_| ())
    }

    async fn modify_all_snapshot(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        self.commit_modify(modify).await
    }

    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>> {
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
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use crate::store::StoreError;
    use galax_common::RouteDefinition;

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
    async fn failed_backend_reload_retries_without_advancing_sequence() {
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
                sequence: 7,
                config: Arc::new(DynamicConfig::default()),
                mask: super::super::ChangeMask::FULL_RELOAD,
                discovery: Default::default(),
            })
            .expect("发送变更事件");

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            store.last_backend_sequence.load(Ordering::Acquire),
            0,
            "加载失败时不得提前推进后端事件序号"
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
            store.last_backend_sequence.load(Ordering::Acquire),
            7,
            "只有成功提交后才能推进事件序号"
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
