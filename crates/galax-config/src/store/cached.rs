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
    ConfigStoreResult, ConfigView, RetryBackoff, StoreError, diff_configs,
};

/// 权威快照监听任务的默认优雅停机等待上限。
const LISTENER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 单个配置仓库装饰器的指标集合。
struct ConfigStoreMetrics {
    registry: Registry,
    reload_failures: IntCounter,
    reload_retries: IntCounter,
    stale_snapshots: IntCounter,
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
        let stale_snapshots = register_int_counter_with_registry!(
            "galax_config_store_stale_snapshots_total",
            "配置仓库丢弃的重复或晚到旧快照累计次数",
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
            stale_snapshots,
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

    fn record_stale(&self) {
        self.stale_snapshots.inc();
    }
}

/// 快照安装结果，用于区分真正提交、无内容变化与旧快照丢弃三种路径。
enum SnapshotInstall {
    /// 内容发生变化并成功提交且已完成保序广播
    Applied,
    /// 修订号更新但配置内容未变化
    Unchanged,
    /// 修订号不大于已应用快照，重复或晚到事件被丢弃
    Stale,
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
/// # 并发与锁边界
/// [`commit_lock`](Self::commit_lock) 仅保护内存中的快照安装、差异计算与修订号递增，
/// 绝不跨越后端网络或数据库 I/O；写操作与重载 I/O 均在锁外完成，返回后端修订号后
/// 再进入短临界区按修订号比较提交，较旧结果会被直接丢弃，从而避免慢 I/O 阻塞外部
/// 快照提交，同时消除旧快照覆盖新状态的竞态。
///
/// # 权衡
/// `Invalidated` 外部变更会多一次后端读取，配置变更属低频冷路径，以少量 I/O 换取
/// 后端实现简洁与强一致性；敏感热路径应优先使用 [`ConfigView::snapshot`]
/// 的零深拷贝共享句柄。
pub struct CachedConfigStore {
    backend: Arc<dyn ConfigBackend>,
    change_subscription: ChangeSubscription,
    snapshot: Arc<ArcSwap<DynamicConfig>>,
    event_tx: broadcast::Sender<ConfigNotification>,
    /// 只保护内存快照安装与修订号推进的短临界区锁，不跨越任何外部 I/O。
    commit_lock: Mutex<()>,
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
        let backend_rx = emitter.subscribe();
        // 先启动变更源再加载初始配置：推送源事件进入已订阅通道，轮询源先建立版本基线。
        let change_subscription = source.start(emitter).await?;
        let initial = backend.load_config().await?;
        let metrics = Arc::new(ConfigStoreMetrics::new()?);
        metrics.record_success();
        let (event_tx, _) = broadcast::channel(64);
        let store = Arc::new(Self {
            backend,
            change_subscription,
            snapshot: Arc::new(ArcSwap::from(initial.config)),
            event_tx,
            commit_lock: Mutex::new(()),
            shutdown_token: CancellationToken::new(),
            listener_task: Mutex::new(None),
            local_revision: AtomicU64::new(0),
            applied_revision: AtomicU64::new(initial.revision),
            metrics,
        });
        store.start_listener(backend_rx);
        Ok(store)
    }

    /// 返回底层持久化仓库引用。
    pub fn backend(&self) -> &Arc<dyn ConfigBackend> {
        &self.backend
    }

    fn start_listener(self: &Arc<Self>, mut rx: broadcast::Receiver<ConfigChange>) {
        let store = self.clone();
        let handle = tokio::spawn(async move {
            let mut pending_reload = false;
            let mut retry_delay = Duration::from_secs(1);
            let mut backoff =
                RetryBackoff::new(Duration::from_secs(1), Duration::from_secs(30), 250);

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
                        store.commit_external_snapshot(config, revision);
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
    ///
    /// 仅执行纯内存安装与广播投递，不包含任何异步等待。
    fn commit_external_snapshot(&self, config: Arc<DynamicConfig>, revision: ConfigRevision) {
        self.commit_snapshot(config, revision);
    }

    /// 从后端重新加载最新快照并提交（用于 `Invalidated`、Lagged 恢复或失败重试）。
    ///
    /// 后端读取在提交锁外完成；返回后按修订号在短临界区内比较提交，若加载期间已有
    /// 更新的本地写入或外部快照安装，本次较旧结果会被直接丢弃。
    async fn reload_pending(&self) -> ConfigStoreResult<()> {
        let loaded = self.backend.load_config().await?;
        self.commit_snapshot(loaded.config, loaded.revision);
        Ok(())
    }

    /// 在短临界区内比较修订号、安装快照并保序发送广播通知，同时更新对应指标。
    ///
    /// 将 `broadcast::Sender::send` 留在 `commit_lock` 内执行（纯内存微秒级操作），
    /// 保证通知在广播通道中的顺序与 `local_revision` 严格一致；修订号不高于当前已安装
    /// 快照时视为重复或晚到旧快照直接丢弃。
    fn commit_snapshot(&self, config: Arc<DynamicConfig>, revision: ConfigRevision) {
        let install = {
            let _install_guard = self.commit_lock.lock();
            let applied_revision = self.applied_revision.load(Ordering::Acquire);
            if revision <= applied_revision {
                log::debug!(
                    "丢弃重复或晚到的旧配置快照 [snapshot_revision={}, applied_revision={}]",
                    revision,
                    applied_revision
                );
                SnapshotInstall::Stale
            } else {
                let previous = self.snapshot.load_full();
                let (mask, discovery) = diff_configs(&previous, &config);
                // 即使内容相同也要推进已应用修订号，后续更旧事件才能被准确识别。
                self.applied_revision.store(revision, Ordering::Release);
                if mask.is_empty() && discovery.is_empty() {
                    SnapshotInstall::Unchanged
                } else {
                    self.snapshot.store(config.clone());
                    let local_revision = self.local_revision.fetch_add(1, Ordering::AcqRel) + 1;
                    let _ = self.event_tx.send(ConfigNotification {
                        local_revision,
                        config,
                        mask,
                        discovery,
                    });
                    SnapshotInstall::Applied
                }
            }
        };
        match install {
            SnapshotInstall::Applied | SnapshotInstall::Unchanged => self.metrics.record_success(),
            SnapshotInstall::Stale => self.metrics.record_stale(),
        }
    }

    async fn commit_modify(&self, modify: ConfigModify) -> ConfigStoreResult<Arc<DynamicConfig>> {
        // 后端写入（可能包含网络/数据库 I/O）在提交锁外执行，完成后按返回修订号提交。
        let updated = self.backend.modify_all(modify).await?;
        self.commit_snapshot(updated.config.clone(), updated.revision);
        Ok(updated.config)
    }
}

impl Drop for CachedConfigStore {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.listener_task.lock().take() {
            handle.abort();
        }
        self.change_subscription.abort();
    }
}

impl ConfigView for CachedConfigStore {
    fn snapshot(&self) -> Arc<DynamicConfig> {
        self.snapshot.load_full()
    }

    fn current_local_revision(&self) -> u64 {
        self.local_revision.load(Ordering::Acquire)
    }

    fn metric_families(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.metrics.registry.gather()
    }
}

#[async_trait::async_trait]
impl ConfigRuntime for CachedConfigStore {
    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<()> {
        self.commit_modify(modify).await.map(|_| ())
    }

    async fn subscribe(&self) -> ConfigStoreResult<broadcast::Receiver<ConfigNotification>> {
        Ok(self.event_tx.subscribe())
    }

    fn shutdown(&self) {
        self.shutdown_token.cancel();
        if let Some(handle) = self.listener_task.lock().take() {
            handle.abort();
        }
        self.change_subscription.abort();
    }

    async fn shutdown_gracefully(&self) {
        self.shutdown_token.cancel();
        self.change_subscription.cancel();
        let listener_task = self.listener_task.lock().take();
        let listener_wait = wait_listener_shutdown(listener_task);
        let subscription_shutdown = self.change_subscription.shutdown();
        tokio::join!(listener_wait, subscription_shutdown);
    }
}

/// 在限定超时内等待配置仓库权威快照监听任务退出，超时后强制中止并回收句柄。
async fn wait_listener_shutdown(listener_task: Option<JoinHandle<()>>) {
    let Some(mut listener_task) = listener_task else {
        return;
    };
    match tokio::time::timeout(LISTENER_SHUTDOWN_TIMEOUT, &mut listener_task).await {
        Ok(Ok(())) => log::debug!("配置仓库权威快照监听任务已优雅退出"),
        Ok(Err(error)) if error.is_panic() => {
            log::error!("配置仓库权威快照监听任务发生 panic: {error}");
        }
        Ok(Err(error)) if error.is_cancelled() => {
            log::debug!("配置仓库权威快照监听任务已中止");
        }
        Ok(Err(error)) => {
            log::warn!("配置仓库权威快照监听任务异常退出: {error}");
        }
        Err(_) => {
            log::warn!(
                "配置仓库权威快照监听任务未在 {}ms 内退出，强制中止",
                LISTENER_SHUTDOWN_TIMEOUT.as_millis()
            );
            listener_task.abort();
            let _ = listener_task.await;
        }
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
            if self
                .load_failures_remaining
                .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(StoreError::Backend("测试注入的配置加载失败".to_string()));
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
        source
            .emitter()
            .emit_versioned(VersionedConfig::new(same_revision, 6));
        tokio::time::sleep(Duration::from_millis(100)).await;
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
}
