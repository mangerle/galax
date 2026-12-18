use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use galax_model::DynamicConfig;

use super::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
use super::contracts::{
    ChangeMask, ConfigBackend, ConfigChange, ConfigModify, ConfigNotification, ConfigRevision,
    ConfigRuntime, ConfigStoreResult, ConfigView, DiscoveryDiff, RetryBackoff, diff_configs,
    diff_for_declared_mask,
};
use super::metrics::ConfigStoreMetrics;

/// 权威快照监听任务的默认优雅停机等待上限。
const LISTENER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// 全量差异计算遇到并发快照更新时的最大重试次数。
const MAX_DIFF_RETRY_ATTEMPTS: usize = 3;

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
/// [`commit_lock`](Self::commit_lock) 仅保护内存中的快照安装、修订号递增与广播发送，
/// 绝不跨越后端网络/数据库 I/O，也不在锁内执行大配置结构比较：未知维度的全量 diff
/// 在锁外的阻塞线程池完成，提交前复核基础快照指针未变化，冲突时重算，避免大配置比较
/// 阻塞 Tokio 工作线程或扩大临界区；声明变更掩码的写路径直接跳过全量 diff。
///
/// [`modify_lock`](Self::modify_lock) 仅串行化同实例本地写请求的「后端修改 + 快照提交」
/// 顺序，不阻塞外部快照提交与重载路径：若并发本地写乱序提交，后提交者仅按自身声明掩码
/// 广播会遗漏先提交者已合入返回配置的其它维度。声明掩码写路径仍要求调用方保证后端不存在
/// 绕过该实例的并发外部写入；外部变更应通过全量 diff 路径提交，空声明掩码会自动回退全量 diff。
///
/// # 权衡
/// `Invalidated` 外部变更会多一次后端读取，配置变更属低频冷路径，以少量 I/O 换取
/// 后端实现简洁与强一致性；敏感热路径应优先使用 [`ConfigView::snapshot`]
/// 的零深拷贝共享句柄。
pub struct CachedConfigStore {
    backend: Arc<dyn ConfigBackend>,
    change_subscription: ChangeSubscription,
    snapshot: Arc<ArcSwap<DynamicConfig>>,
    /// 与 `snapshot` 同步更新的成对视图，保证读者原子读取配置与对应本地修订号。
    consistent_snapshot: ArcSwap<(Arc<DynamicConfig>, u64)>,
    event_tx: broadcast::Sender<ConfigNotification>,
    /// 只保护内存快照安装与修订号推进的短临界区异步锁，不跨越外部 I/O 或 CPU 密集 diff。
    commit_lock: AsyncMutex<()>,
    /// 串行化同实例本地配置写请求（覆盖后端修改 I/O 与快照提交），防止并发写乱序提交导致声明掩码漏维。
    modify_lock: AsyncMutex<()>,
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
        let initial_config = initial.config;
        let store = Arc::new(Self {
            backend,
            change_subscription,
            snapshot: Arc::new(ArcSwap::from(initial_config.clone())),
            consistent_snapshot: ArcSwap::from_pointee((initial_config, 0)),
            event_tx,
            commit_lock: AsyncMutex::new(()),
            modify_lock: AsyncMutex::new(()),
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
        // 监听任务只持有 Weak 引用，避免「任务持 Arc 持有者、持有者又持任务 JoinHandle」
        // 的引用环导致外部释放最后一个 Arc 时 Drop 永不执行、后台任务与订阅永久泄漏。
        let weak = Arc::downgrade(self);
        let shutdown = self.shutdown_token.clone();
        let handle = tokio::spawn(async move {
            let mut pending_reload = false;
            let mut retry_delay = Duration::from_secs(1);
            let mut backoff =
                RetryBackoff::new(Duration::from_secs(1), Duration::from_secs(30), 250);

            loop {
                let received = tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(retry_delay), if pending_reload => {
                        let Some(store) = weak.upgrade() else { break; };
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
                let Some(store) = weak.upgrade() else {
                    break;
                };
                match received {
                    Ok(ConfigChange::Snapshot { config, revision }) => {
                        if store.commit_external_snapshot(config, revision).await {
                            pending_reload = false;
                            backoff.reset();
                        }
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
    async fn commit_external_snapshot(
        &self,
        config: Arc<DynamicConfig>,
        revision: ConfigRevision,
    ) -> bool {
        self.commit_snapshot(config, revision, None).await
    }

    /// 从后端重新加载最新快照并提交（用于 `Invalidated`、Lagged 恢复或失败重试）。
    ///
    /// 后端读取在提交锁外完成；返回后按修订号在短临界区内比较提交，若加载期间已有
    /// 更新的本地写入或外部快照安装，本次较旧结果会被直接丢弃。
    async fn reload_pending(&self) -> ConfigStoreResult<()> {
        let loaded = self.backend.load_config().await?;
        let _ = self
            .commit_snapshot(loaded.config, loaded.revision, None)
            .await;
        Ok(())
    }

    /// 比较修订号、安装快照并保序发送广播通知，同时更新对应指标。
    ///
    /// # 设计原理（Why）
    /// - 声明变更维度的写路径直接使用声明掩码（仅发现源维度需要计算轻量增删明细），
    ///   省去十万/百万级路由与插件的全量结构比较；
    /// - 未声明维度的外部快照在锁外的阻塞线程池执行 [`diff_configs`]，计算完成后在
    ///   `commit_lock` 内复核基础快照指针与修订号；若期间已有新快照提交则重算，
    ///   连续冲突时降级为全量重载标记，保证后端已写入的配置不丢失。
    ///
    /// 返回 `true` 表示快照已安装或已是最新（可视为当前加载完成）；返回 `false` 表示
    /// 该快照因修订号陈旧被丢弃，调用方不得据此清除待重载重试状态。
    async fn commit_snapshot(
        &self,
        config: Arc<DynamicConfig>,
        revision: ConfigRevision,
        declared_mask: Option<ChangeMask>,
    ) -> bool {
        for attempt in 0..MAX_DIFF_RETRY_ATTEMPTS {
            let base_snapshot = self.snapshot.load_full();
            let (mask, discovery) = match declared_mask {
                Some(declared) => diff_for_declared_mask(&base_snapshot, &config, declared),
                None => {
                    let previous = Arc::clone(&base_snapshot);
                    let next = Arc::clone(&config);
                    match tokio::task::spawn_blocking(move || diff_configs(&previous, &next)).await
                    {
                        Ok(result) => result,
                        Err(error) => {
                            log::warn!("配置差异计算任务异常退出，降级按全量重载标记提交: {error}");
                            (ChangeMask::FULL_RELOAD, DiscoveryDiff::default())
                        }
                    }
                }
            };

            let install_guard = self.commit_lock.lock().await;
            let applied_revision = self.applied_revision.load(Ordering::Acquire);
            if revision <= applied_revision {
                log::debug!(
                    "丢弃重复或晚到的旧配置快照 [snapshot_revision={}, applied_revision={}]",
                    revision,
                    applied_revision
                );
                self.metrics.record_stale();
                return false;
            }
            if !Arc::ptr_eq(&self.snapshot.load_full(), &base_snapshot) {
                if attempt + 1 < MAX_DIFF_RETRY_ATTEMPTS {
                    log::debug!(
                        "配置差异计算期间快照已更新，重新计算 [attempt={}/{}]",
                        attempt + 1,
                        MAX_DIFF_RETRY_ATTEMPTS
                    );
                    drop(install_guard);
                    continue;
                }
                log::warn!(
                    "配置差异计算连续 {} 次遇到并发快照更新，降级按全量重载标记提交",
                    MAX_DIFF_RETRY_ATTEMPTS
                );
                self.install_snapshot_locked(
                    config,
                    revision,
                    ChangeMask::FULL_RELOAD,
                    DiscoveryDiff::default(),
                );
                return true;
            }
            self.install_snapshot_locked(config, revision, mask, discovery);
            return true;
        }
        false
    }

    /// 在持 `commit_lock` 时推进修订号并原子安装快照、保序广播通知。
    fn install_snapshot_locked(
        &self,
        config: Arc<DynamicConfig>,
        revision: ConfigRevision,
        mask: ChangeMask,
        discovery: DiscoveryDiff,
    ) {
        // 即使内容相同也要推进已应用修订号，后续更旧事件才能被准确识别。
        self.applied_revision.store(revision, Ordering::Release);
        if mask.is_empty() && discovery.is_empty() {
            self.metrics.record_success();
            return;
        }
        let local_revision = self.local_revision.fetch_add(1, Ordering::AcqRel) + 1;
        self.snapshot.store(config.clone());
        self.consistent_snapshot
            .store(Arc::new((config.clone(), local_revision)));
        let _ = self.event_tx.send(ConfigNotification {
            local_revision,
            config,
            mask,
            discovery,
        });
        self.metrics.record_success();
    }

    async fn commit_modify(
        &self,
        modify: ConfigModify,
        declared_mask: Option<ChangeMask>,
    ) -> ConfigStoreResult<Arc<DynamicConfig>> {
        // 空声明掩码无法覆盖任何变更维度，按未声明维度回退全量 diff，避免漏装快照或漏发通知。
        let declared_mask = declared_mask.filter(|&mask| !mask.is_empty());
        // 同实例本地写按进入顺序串行执行后端修改与快照提交：若不串行，后发起的写可能先完成提交，
        // 仅广播自身声明掩码而遗漏前一写已合并进返回配置的其它维度；外部快照提交不经过此锁。
        let _modify_guard = self.modify_lock.lock().await;
        // 后端写入（可能包含网络/数据库 I/O）在提交锁外执行，完成后按返回修订号提交。
        let updated = self.backend.modify_all(modify).await?;
        let _ = self
            .commit_snapshot(updated.config.clone(), updated.revision, declared_mask)
            .await;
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

    fn snapshot_with_revision(&self) -> (Arc<DynamicConfig>, u64) {
        let pair = self.consistent_snapshot.load_full();
        (Arc::clone(&pair.0), pair.1)
    }

    fn metric_families(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.metrics.gather()
    }
}

#[async_trait::async_trait]
impl ConfigRuntime for CachedConfigStore {
    async fn modify_all(&self, modify: ConfigModify) -> ConfigStoreResult<()> {
        self.commit_modify(modify, None).await.map(|_| ())
    }

    async fn modify_all_with_mask(
        &self,
        mask: ChangeMask,
        modify: ConfigModify,
    ) -> ConfigStoreResult<()> {
        self.commit_modify(modify, Some(mask)).await.map(|_| ())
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
#[path = "cached_tests.rs"]
mod tests;
