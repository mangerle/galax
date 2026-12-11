use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use galax_runtime_api::LifecycleState;
use tokio_util::sync::CancellationToken;

fn state_from_raw(raw: u8) -> LifecycleState {
    match raw {
        0 => LifecycleState::Starting,
        1 => LifecycleState::Ready,
        2 => LifecycleState::Draining,
        _ => LifecycleState::Failed,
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
        state_from_raw(self.state.load(Ordering::Acquire))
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
