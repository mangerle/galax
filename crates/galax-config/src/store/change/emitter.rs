//! 配置变更事件发射器与统一后台任务句柄。
//!
//! 各配置后端只负责把最新配置内容交给 [`ChangeEmitter`]，由它统一完成
//! 有界广播通道管理、原始内容指纹去重与事件发送；后台任务统一由
//! [`ChangeSubscription`] 以 RAII 形式取消和回收。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use galax_model::DynamicConfig;

use crate::store::contracts::{ConfigChange, ConfigRevision, VersionedConfig, content_fingerprint};

/// 内容指纹类型（字节长度 + 轻量哈希）。
pub(crate) type ContentFingerprint = (usize, u64);

/// 进程内共享的单调修订号时钟，供无服务端版本的推送源与持久化后端共享排序。
#[derive(Debug, Clone)]
pub(crate) struct RevisionClock {
    next: Arc<AtomicU64>,
}

impl RevisionClock {
    pub(crate) fn new() -> Self {
        Self {
            next: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn next_revision(&self) -> ConfigRevision {
        self.next.fetch_add(1, Ordering::AcqRel) + 1
    }
}

impl Default for RevisionClock {
    fn default() -> Self {
        Self::new()
    }
}

struct ChangeEmitterInner {
    tx: broadcast::Sender<ConfigChange>,
    last_content_fingerprint: Mutex<Option<ContentFingerprint>>,
}

/// 配置变更事件发射器（可廉价克隆，供后台任务与管理端共享）。
#[derive(Clone)]
pub struct ChangeEmitter {
    inner: Arc<ChangeEmitterInner>,
}

impl std::fmt::Debug for ChangeEmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChangeEmitter").finish_non_exhaustive()
    }
}

impl ChangeEmitter {
    /// 创建默认容量（64）的变更事件发射器。
    pub fn new() -> Self {
        Self::with_capacity(64)
    }

    /// 创建指定有界容量的事件广播通道。
    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(1));
        Self {
            inner: Arc::new(ChangeEmitterInner {
                tx,
                last_content_fingerprint: Mutex::new(None),
            }),
        }
    }

    /// 订阅原始变更事件流。
    pub fn subscribe(&self) -> broadcast::Receiver<ConfigChange> {
        self.inner.tx.subscribe()
    }

    /// 计算配置文本指纹，供调用方在阻塞线程池中单次计算并跨去重/发射复用。
    pub(crate) fn fingerprint(content: &str) -> ContentFingerprint {
        content_fingerprint(content)
    }

    /// 当前内容指纹是否与最近一次已处理内容一致。
    pub fn is_content_known(&self, content: &str) -> bool {
        self.is_fingerprint_known(Self::fingerprint(content))
    }

    /// 按已计算内容指纹判断是否与最近一次已处理内容一致。
    pub(crate) fn is_fingerprint_known(&self, fingerprint: ContentFingerprint) -> bool {
        *self.inner.last_content_fingerprint.lock() == Some(fingerprint)
    }

    /// 记录一份已观测内容（用于解析失败后避免重复解析刷屏）。
    pub fn mark_content_seen(&self, content: &str) {
        self.mark_fingerprint_seen(Self::fingerprint(content));
    }

    /// 记录一份已观测内容指纹。
    pub(crate) fn mark_fingerprint_seen(&self, fingerprint: ContentFingerprint) {
        *self.inner.last_content_fingerprint.lock() = Some(fingerprint);
    }

    /// 当原始内容相对最近一次已发射内容发生变化时，直接广播完整快照与修订号。
    ///
    /// 返回 `true` 表示事件已发送，`false` 表示相同内容被指纹去重。
    pub fn emit_content(
        &self,
        content: &str,
        config: DynamicConfig,
        revision: ConfigRevision,
    ) -> bool {
        self.emit_parsed_content(Self::fingerprint(content), config, revision)
    }

    /// 按已计算内容指纹广播解析后的配置快照，避免大配置重复全量扫描。
    ///
    /// 返回 `true` 表示事件已发送，`false` 表示相同内容被指纹去重。
    pub(crate) fn emit_parsed_content(
        &self,
        fingerprint: ContentFingerprint,
        config: DynamicConfig,
        revision: ConfigRevision,
    ) -> bool {
        {
            let mut guard = self.inner.last_content_fingerprint.lock();
            if *guard == Some(fingerprint) {
                return false;
            }
            *guard = Some(fingerprint);
        }
        let _ = self.inner.tx.send(ConfigChange::snapshot(config, revision));
        true
    }

    /// 直接广播一个已经解析完成的版本化快照（用于按版本号去重的轮询源）。
    pub fn emit_versioned(&self, snapshot: VersionedConfig) {
        let _ = self.inner.tx.send(ConfigChange::Snapshot {
            config: snapshot.config,
            revision: snapshot.revision,
        });
    }

    /// 广播配置失效信号，由上层重新调用后端加载最新配置。
    pub fn emit_invalidated(&self) {
        let _ = self.inner.tx.send(ConfigChange::Invalidated);
    }
}

impl Default for ChangeEmitter {
    fn default() -> Self {
        Self::new()
    }
}

/// 变更订阅任务默认优雅停机等待上限。
const SUBSCRIPTION_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 变更监听/轮询后台任务的 RAII 生命周期句柄。
///
/// # 设计原理（Why）
/// 取消令牌用于通知任务完成在途操作后自行退出；[`shutdown`](Self::shutdown) 在限定
/// 超时内等待任务句柄结束，超时才强制中止，避免硬杀正在收尾的任务。`Drop` 保留
/// 同步取消加中止作为最后兜底，防止句柄泄漏后遗留孤儿任务。
pub struct ChangeSubscription {
    task_name: &'static str,
    shutdown: CancellationToken,
    task: Mutex<Option<JoinHandle<()>>>,
    abort_handle: tokio::task::AbortHandle,
}

impl ChangeSubscription {
    /// 从任务名、取消令牌与任务句柄构造。
    ///
    /// 任务名用于停机日志定位；`Drop` 会同步取消并中止任务。
    pub fn new(task_name: &'static str, shutdown: CancellationToken, task: JoinHandle<()>) -> Self {
        let abort_handle = task.abort_handle();
        Self {
            task_name,
            shutdown,
            task: Mutex::new(Some(task)),
            abort_handle,
        }
    }

    /// 仅发送取消信号，不等待不中止，供调用方并行启动多个停机流程。
    pub(crate) fn cancel(&self) {
        self.shutdown.cancel();
    }

    /// 同步兜底停机：立即取消并中止后台任务（幂等），不等待任务收尾。
    pub fn abort(&self) {
        self.shutdown.cancel();
        self.abort_handle.abort();
    }

    /// 优雅停止后台任务：先发出取消信号，再在默认超时内等待任务退出并回收句柄。
    ///
    /// 超时后会强制中止任务并等待句柄回收，确保不会遗留脱缰任务。
    pub async fn shutdown(&self) {
        self.shutdown_with_timeout(SUBSCRIPTION_SHUTDOWN_TIMEOUT)
            .await;
    }

    /// 以指定超时执行优雅停止，供需要自定义停机窗口的调用方使用。
    ///
    /// 多次调用幂等：任务句柄被首次调用取出后，后续调用只重复发送取消信号并立即返回。
    pub async fn shutdown_with_timeout(&self, timeout: Duration) {
        self.cancel();
        let Some(mut task) = self.task.lock().take() else {
            return;
        };
        match tokio::time::timeout(timeout, &mut task).await {
            Ok(result) => log_task_exit(self.task_name, result),
            Err(_) => {
                log::warn!(
                    "配置变更订阅后台任务未在 {}ms 内退出，强制中止 [task={}]",
                    timeout.as_millis(),
                    self.task_name
                );
                self.abort_handle.abort();
                log_task_exit(self.task_name, task.await);
            }
        }
    }
}

/// 记录后台任务优雅退出结果，区分正常退出、中止与 panic。
fn log_task_exit(task_name: &'static str, result: Result<(), tokio::task::JoinError>) {
    match result {
        Ok(()) => log::debug!("配置变更订阅后台任务已优雅退出 [task={task_name}]"),
        Err(error) if error.is_panic() => {
            log::error!("配置变更订阅后台任务发生 panic [task={task_name}]: {error}");
        }
        Err(error) if error.is_cancelled() => {
            log::debug!("配置变更订阅后台任务已中止 [task={task_name}]");
        }
        Err(error) => {
            log::warn!("配置变更订阅后台任务异常退出 [task={task_name}]: {error}");
        }
    }
}

impl Drop for ChangeSubscription {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[tokio::test]
    async fn graceful_shutdown_cancels_and_waits_for_task_cleanup() {
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let cleaned = Arc::new(AtomicBool::new(false));
        let cleaned_flag = cleaned.clone();
        let task = tokio::spawn(async move {
            task_shutdown.cancelled().await;
            tokio::task::yield_now().await;
            cleaned_flag.store(true, Ordering::Release);
        });
        let subscription = ChangeSubscription::new("测试优雅停机任务", shutdown, task);

        subscription.shutdown().await;
        assert!(
            cleaned.load(Ordering::Acquire),
            "优雅停机必须等待任务完成在途清理后再返回"
        );
        subscription.shutdown().await;
    }

    #[tokio::test]
    async fn graceful_shutdown_aborts_task_after_timeout() {
        let cleanup_ran = Arc::new(AtomicBool::new(false));
        let guard_flag = cleanup_ran.clone();
        let task = tokio::spawn(async move {
            let _guard = DropFlag(guard_flag);
            std::future::pending::<()>().await;
        });
        let subscription = ChangeSubscription::new("测试超时任务", CancellationToken::new(), task);

        subscription
            .shutdown_with_timeout(Duration::from_millis(20))
            .await;
        assert!(
            cleanup_ran.load(Ordering::Acquire),
            "超时后应强制中止任务并回收其资源"
        );
    }

    #[tokio::test]
    async fn drop_cancels_and_aborts_background_task() {
        let shutdown = CancellationToken::new();
        let cleanup = Arc::new(AtomicBool::new(false));
        let cleanup_flag = cleanup.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let started_notify = started.clone();
        let task = tokio::spawn(async move {
            let _guard = DropFlag(cleanup_flag);
            started_notify.notify_one();
            std::future::pending::<()>().await;
        });
        started.notified().await;
        let token = shutdown.clone();
        let subscription = ChangeSubscription::new("测试析构兜底任务", shutdown, task);

        drop(subscription);
        assert!(token.is_cancelled(), "Drop 应同步发送取消信号");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !cleanup.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Drop 应保留同步中止兜底");
    }
    #[tokio::test]
    async fn emit_content_deduplicates_same_content_and_preserves_revision() {
        let emitter = ChangeEmitter::new();
        let mut rx = emitter.subscribe();
        let config = DynamicConfig::default();

        assert!(emitter.emit_content("same-content", config.clone(), 7));
        assert!(
            !emitter.emit_content("same-content", config.clone(), 8),
            "相同内容必须被指纹去重"
        );
        let change = rx.recv().await.expect("应收到首个快照事件");
        match change {
            ConfigChange::Snapshot { revision, .. } => assert_eq!(revision, 7),
            ConfigChange::Invalidated => panic!("不应收到失效事件"),
        }
        assert!(rx.try_recv().is_err(), "去重内容不得重复广播");

        let fingerprint = ChangeEmitter::fingerprint("same-content");
        assert!(emitter.is_fingerprint_known(fingerprint));
        assert!(!emitter.emit_parsed_content(fingerprint, config, 9));
    }
}
