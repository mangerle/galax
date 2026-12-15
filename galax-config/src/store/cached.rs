use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use parking_lot::Mutex;
use prometheus::{
    IntCounter, IntGauge, Registry, register_int_counter_with_registry,
    register_int_gauge_with_registry,
};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use galax_model::DynamicConfig;

use super::contracts::{
    ConfigModify, ConfigNotification, ConfigStore, ConfigStoreResult, StoreError, diff_configs,
};

/// 单个配置仓库装饰器的指标集合。
struct ConfigStoreMetrics {
    registry: Registry,
    reload_failures: IntCounter,
    reload_retries: IntCounter,
    consecutive_failures: IntGauge,
    last_success_timestamp: IntGauge,
}

impl ConfigStoreMetrics {
    fn new() -> ConfigStoreResult<Self> {
        let registry = Registry::new();
        let reload_failures = register_int_counter_with_registry!(
            "galax_config_store_reload_failures_total",
            "配置仓库外部变更重载失败累计次数",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        let reload_retries = register_int_counter_with_registry!(
            "galax_config_store_reload_retries_total",
            "配置仓库外部变更重载重试累计次数",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        let consecutive_failures = register_int_gauge_with_registry!(
            "galax_config_store_consecutive_failures",
            "配置仓库当前连续重载失败次数",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        let last_success_timestamp = register_int_gauge_with_registry!(
            "galax_config_store_last_success_timestamp_seconds",
            "配置仓库最近一次成功提交的 Unix 秒时间戳",
            &registry
        )
        .map_err(|error| StoreError::Backend(format!("注册配置仓库指标失败: {error}")))?;
        Ok(Self {
            registry,
            reload_failures,
            reload_retries,
            consecutive_failures,
            last_success_timestamp,
        })
    }

    fn record_failure(&self) {
        self.reload_failures.inc();
        self.consecutive_failures.inc();
    }

    fn record_success(&self) {
        self.consecutive_failures.set(0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or_default();
        self.last_success_timestamp.set(now);
    }
}

/// 尚未成功提交的外部变更。
struct PendingReload {
    /// 已知后端修订号；落后恢复路径可能只有最新快照而没有修订号。
    revision: Option<u64>,
}

fn next_retry_delay(current: Duration) -> Duration {
    (current * 2).min(Duration::from_secs(30))
}

/// 配置仓库权威快照装饰器。
///
/// # 设计原理（Why）
/// 裸后端只负责持久化与提供外部变更信号，内存快照、差异计算和通知提交统一收敛到
/// 本装饰器：写操作返回后立即提交新快照并广播，外部变更则先重读后端最新内容再提交。
/// 这消除了各后端各自维护 `prev` 基线导致的“广播失败后永久漏维度”，也让控制台与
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
    last_backend_revision: AtomicU64,
    local_revision: AtomicU64,
    metrics: Arc<ConfigStoreMetrics>,
}

impl CachedConfigStore {
    /// 构造快照装饰器并启动外部变更监听。
    ///
    /// # Errors
    /// 后端的首次订阅或初始配置加载失败时返回错误，避免控制面在无权威快照的情况下启动。
    pub async fn new(backend: Arc<dyn ConfigStore>) -> ConfigStoreResult<Arc<Self>> {
        let mut backend_rx = backend.subscribe().await?;
        let initial = backend.load_config().await?;
        let metrics = Arc::new(ConfigStoreMetrics::new()?);
        let (event_tx, _) = broadcast::channel(64);
        let store = Arc::new(Self {
            backend,
            snapshot: Arc::new(ArcSwap::from_pointee(initial)),
            event_tx,
            commit_lock: tokio::sync::Mutex::new(()),
            shutdown_token: CancellationToken::new(),
            listener_task: Mutex::new(None),
            last_backend_revision: AtomicU64::new(0),
            local_revision: AtomicU64::new(0),
            metrics,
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
                        store.metrics.reload_retries.inc();
                        let pending = pending_reload
                            .as_ref()
                            .and_then(|pending| pending.revision);
                        match store.reload_pending(pending).await {
                            Ok(()) => {
                                pending_reload = None;
                                retry_delay = Duration::from_secs(1);
                            }
                            Err(e) => {
                                store.metrics.record_failure();
                                retry_delay = next_retry_delay(retry_delay);
                                log::warn!(
                                    "配置仓库外部变更重试失败，继续保留旧快照并退避 [pending_revision={:?}, next_retry={}s]: {:?}",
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
                        let revision = notification.local_revision;
                        if revision <= store.last_backend_revision.load(Ordering::Acquire) {
                            continue;
                        }
                        if pending_reload
                            .as_ref()
                            .and_then(|pending| pending.revision)
                            .is_some_and(|pending| revision < pending)
                        {
                            continue;
                        }
                        if store.backend.notification_carries_snapshot() {
                            store
                                .commit_external_snapshot(revision, notification.config)
                                .await;
                            pending_reload = None;
                            retry_delay = Duration::from_secs(1);
                        } else {
                            pending_reload = Some(PendingReload {
                                revision: Some(revision),
                            });
                            match store.reload_pending(Some(revision)).await {
                                Ok(()) => {
                                    pending_reload = None;
                                    retry_delay = Duration::from_secs(1);
                                }
                                Err(e) => {
                                    store.metrics.record_failure();
                                    retry_delay = next_retry_delay(Duration::from_secs(1));
                                    log::warn!(
                                        "配置后端外部变更重载失败，保留当前权威快照并进入重试 [revision={}, next_retry={}s]: {:?}",
                                        revision,
                                        retry_delay.as_secs(),
                                        e
                                    );
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        log::warn!("配置后端通知落后 {} 批，从后端重载最新快照", skipped);
                        let pending = pending_reload.as_ref().and_then(|pending| pending.revision);
                        pending_reload = Some(PendingReload { revision: pending });
                        match store.reload_pending(pending).await {
                            Ok(()) => {
                                pending_reload = None;
                                retry_delay = Duration::from_secs(1);
                            }
                            Err(e) => {
                                store.metrics.record_failure();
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

    /// 直接提交后端通知已携带的完整快照，消除重复读盘/查库/RPC 与二次解析。
    async fn commit_external_snapshot(&self, revision: u64, config: Arc<DynamicConfig>) {
        let notif = {
            let _commit_guard = self.commit_lock.lock().await;
            self.install_locked(config)
        };
        if let Some(notif) = notif {
            let _ = self.event_tx.send(notif);
        }
        self.last_backend_revision
            .store(revision, Ordering::Release);
        self.metrics.record_success();
    }

    /// 重载尚未提交的外部变更（仅用于 Lagged 恢复或失败重试）；只有成功安装快照后才推进后端修订号。
    async fn reload_pending(&self, revision: Option<u64>) -> ConfigStoreResult<()> {
        match revision {
            Some(revision) => {
                self.reload_and_commit().await?;
                self.last_backend_revision
                    .store(revision, Ordering::Release);
            }
            None => self.reload_and_commit().await?,
        }
        self.metrics.record_success();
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
        let local_revision = self.local_revision.fetch_add(1, Ordering::AcqRel) + 1;
        Some(ConfigNotification {
            local_revision,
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
    fn metric_families(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.metrics.registry.gather()
    }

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

    fn current_local_revision(&self) -> u64 {
        self.local_revision.load(Ordering::Acquire)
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
#[path = "cached/tests.rs"]
mod tests;
