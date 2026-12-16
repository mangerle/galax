use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use galax_model::DynamicConfig;

use super::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
use super::contracts::{
    ConfigBackend, ConfigChange, ConfigModify, ConfigNotification, ConfigRevision, ConfigRuntime,
    ConfigStoreResult, ConfigView, RetryBackoff, diff_configs,
};
use super::metrics::ConfigStoreMetrics;

/// 权威快照监听任务的默认优雅停机等待上限。
const LISTENER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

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
        self.metrics.gather()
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
#[path = "cached_tests.rs"]
mod tests;
