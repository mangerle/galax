//! 匀速排队并发等待槽位控制器与 RAII 守卫（即使异步取消/断连也保证原子归还名额）。

use std::sync::atomic::{AtomicU32, Ordering};

/// 单插件实例级并发等待计数器。
pub(super) struct QueueLimiterState {
    pub(super) max_wait_ms: u64,
    pub(super) max_waiting: u32,
    waiting: AtomicU32,
}

impl QueueLimiterState {
    pub(super) fn new(max_wait_ms: u64, max_waiting: u32) -> Self {
        Self {
            max_wait_ms,
            max_waiting,
            waiting: AtomicU32::new(0),
        }
    }

    /// 原子抢占一个等待槽位；达到 `max_waiting` 上限时立即返回 `None`。
    pub(super) fn try_acquire_slot(&self) -> Option<WaitingGuard<'_>> {
        let mut cur = self.waiting.load(Ordering::Relaxed);
        loop {
            if cur >= self.max_waiting {
                return None;
            }
            match self.waiting.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(WaitingGuard { state: self }),
                Err(actual) => cur = actual,
            }
        }
    }
}

/// 并发等待槽位 RAII 守卫，析构时自动释放计数。
pub(super) struct WaitingGuard<'a> {
    state: &'a QueueLimiterState,
}

impl Drop for WaitingGuard<'_> {
    fn drop(&mut self) {
        self.state.waiting.fetch_sub(1, Ordering::Release);
    }
}
