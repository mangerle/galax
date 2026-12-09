use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::atomic::{AtomicUsize, Ordering};

/// MCP 响应体缓冲默认全局上限（128MB）。
const DEFAULT_MCP_RESPONSE_MEMORY_LIMIT: usize = 128 * 1024 * 1024;

static MCP_RESPONSE_MEMORY_LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_MCP_RESPONSE_MEMORY_LIMIT);
static MCP_RESPONSE_MEMORY_USED: AtomicUsize = AtomicUsize::new(0);

/// MCP 上游响应体缓冲的全局 RAII 预留。
///
/// 单个请求仍受 `response_buffer_limit` 约束；该预留在所有并发 MCP 请求之间共享，
/// 防止大量请求同时缓冲 16MB 响应造成总内存无上限增长。
#[derive(Default)]
pub(crate) struct McpResponseReservation {
    bytes: usize,
}

impl McpResponseReservation {
    /// 尝试为当前请求追加预留指定字节数。
    pub(crate) fn try_grow(&mut self, additional: usize) -> bool {
        if additional == 0 {
            return true;
        }
        if !try_reserve_counter(
            &MCP_RESPONSE_MEMORY_USED,
            MCP_RESPONSE_MEMORY_LIMIT.load(Ordering::Relaxed),
            additional,
        ) {
            return false;
        }
        self.bytes = self.bytes.saturating_add(additional);
        true
    }

    /// 立即归还当前请求占用的全部响应缓冲预算。
    pub(crate) fn clear(&mut self) {
        release_counter(&MCP_RESPONSE_MEMORY_USED, self.bytes);
        self.bytes = 0;
    }

    /// 返回当前预留的字节数。
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Debug for McpResponseReservation {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("McpResponseReservation")
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl Drop for McpResponseReservation {
    fn drop(&mut self) {
        self.clear();
    }
}

/// 原子字节计数预留：成功返回 `true`，超过上限或计数溢出返回 `false`。
pub(crate) fn try_reserve_counter(counter: &AtomicUsize, limit: usize, bytes: usize) -> bool {
    if bytes == 0 {
        return true;
    }
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let Some(next) = current.checked_add(bytes) else {
            return false;
        };
        if next > limit {
            return false;
        }
        match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

/// 安全归还原子字节计数，饱和减防止计数下溢。
pub(crate) fn release_counter(counter: &AtomicUsize, bytes: usize) {
    if bytes == 0 {
        return;
    }
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_sub(bytes);
        match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_grows_and_releases_on_drop() {
        let before = MCP_RESPONSE_MEMORY_USED.load(Ordering::Relaxed);
        {
            let mut reservation = McpResponseReservation::default();
            assert!(reservation.try_grow(1024));
            assert_eq!(reservation.bytes(), 1024);
            assert!(MCP_RESPONSE_MEMORY_USED.load(Ordering::Relaxed) >= before + 1024);
        }
        assert_eq!(MCP_RESPONSE_MEMORY_USED.load(Ordering::Relaxed), before);
    }

    #[test]
    fn counter_rejects_overflow_and_respects_limit() {
        let counter = AtomicUsize::new(usize::MAX - 1);
        assert!(!try_reserve_counter(&counter, usize::MAX, 2));
        let counter = AtomicUsize::new(8);
        assert!(!try_reserve_counter(&counter, 10, 3));
        assert!(try_reserve_counter(&counter, 10, 2));
    }
}
