use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use tokio_util::sync::CancellationToken;

/// 网关生命周期状态。
///
/// 使用单一状态机表达启动、就绪、排空和故障，避免 `ready` 布尔标志与停机令牌
/// 分别变化时出现「停止信号已触发但数据面仍认为自己就绪」的矛盾状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LifecycleState {
    /// 配置尚未完成首次提交，数据面拒绝接收流量。
    Starting = 0,
    /// 配置已提交，数据面接受流量。
    Ready = 1,
    /// 网关正在优雅停机，不再接受新请求。
    Draining = 2,
    /// 控制面发生不可恢复故障，数据面拒绝接收新流量。
    Failed = 3,
}

impl LifecycleState {
    /// 返回适合日志与可观测性输出的小写状态名。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Draining => "draining",
            Self::Failed => "failed",
        }
    }

    /// 只有就绪状态允许数据面接收新请求。
    pub const fn accepts_requests(self) -> bool {
        matches!(self, Self::Ready)
    }

    fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::Starting,
            1 => Self::Ready,
            2 => Self::Draining,
            _ => Self::Failed,
        }
    }
}

/// 网关生命周期协调器。
///
/// 状态转换与停机令牌共同封装，保证所有消费方看到一致的生命周期语义：
/// - 首次配置提交只允许 `Starting -> Ready`；
/// - 停机只允许进入 `Draining`，不会覆盖已有的 `Failed`；
/// - 控制面故障进入 `Failed` 后不可被后续配置提交或普通停机复活。
#[derive(Clone)]
pub(crate) struct Lifecycle {
    state: Arc<AtomicU8>,
    shutdown: CancellationToken,
}

impl Lifecycle {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(AtomicU8::new(LifecycleState::Starting as u8)),
            shutdown: CancellationToken::new(),
        }
    }

    pub(crate) fn state(&self) -> LifecycleState {
        LifecycleState::from_raw(self.state.load(Ordering::Acquire))
    }

    pub(crate) fn mark_ready(&self) -> bool {
        self.state
            .compare_exchange(
                LifecycleState::Starting as u8,
                LifecycleState::Ready as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn begin_drain(&self) {
        let mut current = self.state.load(Ordering::Acquire);
        while current != LifecycleState::Failed as u8 {
            match self.state.compare_exchange_weak(
                current,
                LifecycleState::Draining as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.shutdown.cancel();
    }

    pub(crate) fn fail(&self) {
        self.state
            .store(LifecycleState::Failed as u8, Ordering::Release);
        self.shutdown.cancel();
    }

    pub(crate) fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_rejects_revival_after_failure() {
        let lifecycle = Lifecycle::new();
        assert_eq!(lifecycle.state(), LifecycleState::Starting);
        assert!(lifecycle.mark_ready());
        assert_eq!(lifecycle.state(), LifecycleState::Ready);

        lifecycle.fail();
        assert_eq!(lifecycle.state(), LifecycleState::Failed);
        assert!(!lifecycle.mark_ready());
        assert_eq!(lifecycle.state(), LifecycleState::Failed);
    }

    #[test]
    fn lifecycle_draining_does_not_override_failure() {
        let lifecycle = Lifecycle::new();
        lifecycle.fail();
        lifecycle.begin_drain();
        assert_eq!(lifecycle.state(), LifecycleState::Failed);
        assert!(lifecycle.shutdown_token().is_cancelled());
    }
}
