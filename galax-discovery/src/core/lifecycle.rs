use std::time::Duration;

use parking_lot::Mutex;
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;

/// 后台任务默认优雅停机等待上限。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 发现源后台任务生命周期管理器。
///
/// # 设计原理（Why）
/// 轮询任务、Nacos 自动退订监控等后台任务统一纳入 [`JoinSet`]，由同一取消令牌
/// 触发退出；`shutdown` 先发取消信号并限时等待任务自行收尾，超时才强制中止。
/// `Drop` 保留同步取消 + 中止作为兜底，防止句柄泄漏后遗留孤儿任务。
///
/// # 权衡
/// `spawn` 与 `shutdown` 存在天然竞态：停机开始后新提交的任务会被直接丢弃。
/// 发现源生命周期内不会在停机后继续派生任务，因此该行为是安全的。
pub(crate) struct Lifecycle {
    shutdown: CancellationToken,
    tasks: Mutex<Option<JoinSet<()>>>,
}

impl Lifecycle {
    /// 创建生命周期管理器。
    pub(crate) fn new() -> Self {
        Self {
            shutdown: CancellationToken::new(),
            tasks: Mutex::new(Some(JoinSet::new())),
        }
    }

    /// 返回停机取消令牌的克隆，供后台任务监听。
    pub(crate) fn token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// 是否已进入停机或已销毁状态。
    pub(crate) fn is_cancelled(&self) -> bool {
        self.shutdown.is_cancelled()
    }

    /// 纳管并启动一个后台任务。
    ///
    /// 同时顺带回收已结束的任务句柄，避免长期运行的源持续累积已完成任务。
    pub(crate) fn spawn<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut guard = self.tasks.lock();
        let Some(tasks) = guard.as_mut() else {
            log::debug!("服务发现生命周期已进入停机阶段，拒绝启动新后台任务");
            return;
        };
        while let Some(result) = tasks.try_join_next() {
            log_task_result(result);
        }
        tasks.spawn(future);
    }

    /// 立即取消并中止全部后台任务（幂等）。
    pub(crate) fn abort(&self) {
        self.shutdown.cancel();
        if let Some(tasks) = self.tasks.lock().as_mut() {
            tasks.abort_all();
        }
    }

    /// 优雅停止全部后台任务：先取消，再在默认超时内等待退出，超时后强制中止。
    pub(crate) async fn shutdown(&self) {
        self.shutdown.cancel();
        let mut tasks = self.tasks.lock().take();
        let Some(tasks) = tasks.as_mut() else {
            return;
        };

        let joined = tokio::time::timeout(SHUTDOWN_TIMEOUT, async {
            while let Some(result) = tasks.join_next().await {
                log_task_result(result);
            }
        })
        .await;

        if joined.is_err() {
            log::warn!(
                "服务发现后台任务未在 {}ms 内退出，强制中止",
                SHUTDOWN_TIMEOUT.as_millis()
            );
            tasks.abort_all();
            while let Some(result) = tasks.join_next().await {
                log_task_result(result);
            }
        }
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        self.abort();
    }
}

/// 记录后台任务退出结果，区分正常退出、中止与 panic。
fn log_task_result(result: Result<(), JoinError>) {
    match result {
        Ok(()) => log::debug!("服务发现后台任务已退出"),
        Err(error) if error.is_panic() => {
            log::error!("服务发现后台任务发生 panic: {error}");
        }
        Err(error) if error.is_cancelled() => {
            log::debug!("服务发现后台任务已中止");
        }
        Err(error) => log::warn!("服务发现后台任务异常退出: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[tokio::test]
    async fn shutdown_waits_for_task_cleanup() {
        let lifecycle = Lifecycle::new();
        let cleaned = Arc::new(AtomicBool::new(false));
        let cleaned_flag = cleaned.clone();
        let token = lifecycle.token();
        lifecycle.spawn(async move {
            token.cancelled().await;
            tokio::task::yield_now().await;
            cleaned_flag.store(true, Ordering::Release);
        });

        lifecycle.shutdown().await;
        assert!(
            cleaned.load(Ordering::Acquire),
            "优雅停机必须等待任务完成在途清理"
        );
    }

    #[tokio::test]
    async fn abort_marks_lifecycle_cancelled_and_is_idempotent() {
        let lifecycle = Lifecycle::new();
        let token = lifecycle.token();
        lifecycle.spawn(std::future::pending());
        lifecycle.abort();
        lifecycle.abort();
        assert!(lifecycle.is_cancelled());
        assert!(token.is_cancelled());
    }
}
