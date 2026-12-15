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

use super::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
use super::contracts::{
    ConfigBackend, ConfigChange, ConfigModify, ConfigNotification, ConfigRevision, ConfigRuntime,
    ConfigStoreResult, RetryBackoff, StoreError, diff_configs,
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

/// 配置仓库权威快照装饰器。
///
/// # 设计原理（Why）
/// 裸 [`ConfigBackend`] 后端只负责持久化读写，[`ConfigChangeSource`] 负责产生原始
/// [`ConfigChange`]；内存权威快照、差异计算、本地修订号、指标与细粒度
/// [`ConfigNotification`] 统一收敛到本装饰器。写操作返回后立即提交新快照并广播；
/// 外部变更按事件类型处理：`Snapshot` 直接零重复 I/O 提交，`Invalidated` 则回读后端
/// 最新内容后提交，失败时指数退避重试。
///
/// # 权衡
/// `Invalidated` 外部变更会多一次后端读取，配置变更属低频冷路径，以少量 I/O 换取
/// 后端实现简洁与强一致性；敏感热路径应优先使用 [`snapshot`](ConfigRuntime::snapshot)
/// 的零深拷贝共享句柄。
pub struct CachedConfigStore {
    backend: Arc<dyn ConfigBackend>,
    change_subscription: ChangeSubscription,
    snapshot: Arc<ArcSwap<DynamicConfig>>,
    event_tx: broadcast::Sender<ConfigNotification>,
    commit_lock: tokio::sync::Mutex<()>,
    shutdown_token: CancellationToken,
    listener_task: Mutex<Option<JoinHandle<()>>>,
    local_revision: AtomicU64,
    /// 最近一次已安装快照的后端修订号，用于拒绝晚到的旧事件。
    applied_revision: AtomicU64,
    metrics: Arc<ConfigStoreMetrics>,
}

impl CachedConfigStore {
    /// 构造快照装饰器并启动外部变更监听。
    ///
    /// # Errors
    /// 后端的首次订阅或初始配置加载失败时返回错误，避免控制面在无权威快照的情况下启动。
    pub async fn new(
        backend: Arc<dyn ConfigBackend>,
        source: Arc<dyn ConfigChangeSource>,
    ) -> ConfigStoreResult<Arc<Self>> {
        let emitter = ChangeEmitter::new();
        let mut backend_rx = emitter.subscribe();
        // 先启动变更源再加载初始配置：推送源事件进入已订阅通道，轮询源先建立版本基线。
        let change_subscription = source.start(emitter).await?;
        let initial = backend.load_config().await?;
        let metrics = Arc::new(ConfigStoreMetrics::new()?);
        let (event_tx, _) = broadcast::channel(64);
        let store = Arc::new(Self {
            backend,
            change_subscription,
            snapshot: Arc::new(ArcSwap::from(initial.config)),
            event_tx,
            commit_lock: tokio::sync::Mutex::new(()),
            shutdown_token: CancellationToken::new(),
            listener_task: Mutex::new(None),
            local_revision: AtomicU64::new(0),
            applied_revision: AtomicU64::new(initial.revision),
            metrics,
        });
        store.start_listener(&mut backend_rx);
        Ok(store)
    }

    /// 返回底层持久化仓库引用。
    pub fn backend(&self) -> &Arc<dyn ConfigBackend> {
        &self.backend
    }

    fn start_listener(self: &Arc<Self>, backend_rx: &mut broadcast::Receiver<ConfigChange>) {
        let mut rx = backend_rx.resubscribe();
        let store = self.clone();
        let handle = tokio::spawn(async move {
            let mut pending_reload = false;
            let mut retry_delay = Duration::from_secs(1);
            let mut backoff = RetryBackoff::new(Duration::from_secs(1), Duration::from_secs(30), 0);

            loop {
                let received = tokio::select! {
                    _ = store.shutdown_token.cancelled() => break,
                    _ = tokio::time::sleep(retry_delay), if pending_reload => {
                        store.metrics.reload_retries.inc();
                        match store.reload_pending().await {
                            Ok(()) => {
                                pending_reload = false;
                                backoff.reset();
                            }
                            Err(error) => {
                                store.metrics.record_failure();
                                retry_delay = backoff.next_delay();
                                log::warn!(
                                    "配置仓库外部变更重试失败，继续保留旧快照并退避 [next_retry={}s]: {error:?}",
                                    retry_delay.as_secs()
                                );
                            }
                        }
                        continue;
                    }
                    received = rx.recv() => received,
                };
                match received {
                    Ok(ConfigChange::Snapshot { config, revision }) => {
                        store.commit_external_snapshot(config, revision).await;
                        pending_reload = false;
                        backoff.reset();
                    }
                    Ok(ConfigChange::Invalidated) => {
                        pending_reload = true;
                        match store.reload_pending().await {
                            Ok(()) => {
                                pending_reload = false;
                                backoff.reset();
                            }
                            Err(error) => {
                                store.metrics.record_failure();
                                retry_delay = backoff.next_delay();
                                log::warn!(
                                    "配置后端外部变更失效后重载失败，保留当前权威快照并进入重试 [next_retry={}s]: {error:?}",
                                    retry_delay.as_secs()
                                );
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        log::warn!("配置后端通知落后 {} 批，从后端重载最新快照", skipped);
                        pending_reload = true;
                        match store.reload_pending().await {
                            Ok(()) => {
                                pending_reload = false;
                                backoff.reset();
                            }
                            Err(error) => {
                                store.metrics.record_failure();
                                retry_delay = backoff.next_delay();
                                log::warn!(
                                    "配置后端落后恢复失败，保留当前权威快照并进入重试 [next_retry={}s]: {error:?}",
                                    retry_delay.as_secs()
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
    async fn commit_external_snapshot(&self, config: Arc<DynamicConfig>, revision: ConfigRevision) {
        let notif = {
            let _commit_guard = self.commit_lock.lock().await;
            self.install_locked(config, revision)
        };
        if let Some(notif) = notif {
            let _ = self.event_tx.send(notif);
        }
        self.metrics.record_success();
    }

    /// 从后端重新加载最新快照并提交（用于 `Invalidated`、Lagged 恢复或失败重试）。
    async fn reload_pending(&self) -> ConfigStoreResult<()> {
        let notif = {
            let _commit_guard = self.commit_lock.lock().await;
            let loaded = self.backend.load_config().await?;
            self.install_locked(loaded.config, loaded.revision)
        };
        if let Some(notif) = notif {
            let _ = self.event_tx.send(notif);
        }
        self.metrics.record_success();
        Ok(())
    }

    /// 在持有提交锁时安装快照并构造广播通知（广播投递在锁外执行以缩小临界区）。
    ///
    /// 修订号不高于当前已安装快照时视为重复或晚到旧快照直接丢弃，防止旧事件覆盖新状态。
    fn install_locked(
        &self,
        config: Arc<DynamicConfig>,
        revision: ConfigRevision,
    ) -> Option<ConfigNotification> {
        let applied_revision = self.applied_revision.load(Ordering::Acquire);
        if revision <= applied_revision {
            log::debug!(
                "丢弃重复或晚到的旧配置快照 [snapshot_revision={}, applied_revision={}]",
                revision,
                applied_revision
            );
            return None;
        }
        let previous = self.snapshot.load_full();
        let (mask, discovery) = diff_configs(&previous, &config);
        // 即使内容相同也要推进已应用修订号，后续更旧事件才能被准确识别。
        self.applied_revision.store(revision, Ordering::Release);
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

    async fn commit_modify(
        &self,
        modify: ConfigModify<'_>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        let (updated, notif) = {
            let _commit_guard = self.commit_lock.lock().await;
            let updated = self.backend.modify_all(modify).await?;
            let notif = self.install_locked(updated.config.clone(), updated.revision);
            (updated.config, notif)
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
impl ConfigRuntime for CachedConfigStore {
    async fn load_config(&self) -> ConfigStoreResult<DynamicConfig> {
        Ok((*self.snapshot.load_full()).clone())
    }

    async fn modify_all(&self, modify: ConfigModify<'_>) -> ConfigStoreResult<()> {
        self.commit_modify(modify).await.map(|_| ())
    }

    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>> {
        Ok(self.event_tx.subscribe())
    }

    fn snapshot(&self) -> Arc<DynamicConfig> {
        self.snapshot.load_full()
    }

    fn current_local_revision(&self) -> u64 {
        self.local_revision.load(Ordering::Acquire)
    }

    fn metric_families(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.metrics.registry.gather()
    }

    fn shutdown(&self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.listener_task.lock().take() {
            handle.abort();
        }
        self.change_subscription.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio_util::sync::CancellationToken;

    use crate::store::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
    use crate::store::{ConfigBackend, StoreError, VersionedConfig};
    use galax_model::RouteDefinition;

    #[derive(Default)]
    struct MemoryStore {
        config: Mutex<DynamicConfig>,
        revision: AtomicU64,
        load_failures_remaining: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl ConfigBackend for MemoryStore {
        async fn load_config(&self) -> ConfigStoreResult<VersionedConfig> {
            if self
                .load_failures_remaining
                .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(StoreError::Backend("测试注入的配置加载失败".to_string()));
            }
            let config = self.config.lock().clone();
            let revision = self.revision.load(Ordering::Acquire);
            Ok(VersionedConfig::new(config, revision))
        }

        async fn modify_all(&self, modify: ConfigModify<'_>) -> ConfigStoreResult<VersionedConfig> {
            let mut config = self.config.lock();
            modify(&mut config).map_err(|error| StoreError::from_anyhow("测试配置修改", error))?;
            config
                .validate()
                .map_err(super::super::map_validation_error)?;
            let revision = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
            Ok(VersionedConfig::new(config.clone(), revision))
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
        backend.revision.fetch_add(1, Ordering::AcqRel);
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

        let mut stale = DynamicConfig::default();
        stale
            .routes
            .push(RouteDefinition::new("stale-old", "lb://old"));
        source
            .emitter()
            .emit_versioned(VersionedConfig::new(stale, 3));
        tokio::time::sleep(Duration::from_millis(100)).await;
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
        source
            .emitter()
            .emit_versioned(VersionedConfig::new(same_revision, 6));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(store.snapshot().routes[0].id, "newer");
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
}
