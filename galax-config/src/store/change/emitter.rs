//! 配置变更事件发射器与统一后台任务句柄。
//!
//! 各配置后端只负责把最新配置内容交给 [`ChangeEmitter`]，由它统一完成
//! 有界广播通道管理、原始内容指纹去重与事件发送；后台任务统一由
//! [`ChangeSubscription`] 以 RAII 形式取消和回收。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use galax_model::DynamicConfig;

use crate::store::contracts::{ConfigChange, ConfigRevision, VersionedConfig, content_fingerprint};

/// 内容指纹类型（字节长度 + 轻量哈希）。
type ContentFingerprint = (usize, u64);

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

    /// 当前内容指纹是否与最近一次已处理内容一致。
    pub fn is_content_known(&self, content: &str) -> bool {
        *self.inner.last_content_fingerprint.lock() == Some(content_fingerprint(content))
    }

    /// 记录一份已观测内容（用于解析失败后避免重复解析刷屏）。
    pub fn mark_content_seen(&self, content: &str) {
        *self.inner.last_content_fingerprint.lock() = Some(content_fingerprint(content));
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
        let fingerprint = content_fingerprint(content);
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

/// 变更监听/轮询后台任务的 RAII 生命周期句柄。
pub struct ChangeSubscription {
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl ChangeSubscription {
    /// 从取消令牌与任务句柄构造；`Drop` 与 [`shutdown`](Self::shutdown) 都会取消并中止任务。
    pub fn new(shutdown: CancellationToken, task: JoinHandle<()>) -> Self {
        Self { shutdown, task }
    }

    /// 主动取消并中止后台任务（幂等）。
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.task.abort();
    }
}

impl Drop for ChangeSubscription {
    fn drop(&mut self) {
        self.shutdown();
    }
}
