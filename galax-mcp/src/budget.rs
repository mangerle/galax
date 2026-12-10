use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// MCP 默认单项内存预算上限（128MB）。
const DEFAULT_MCP_MEMORY_LIMIT: usize = 128 * 1024 * 1024;

/// 网关实例级 MCP 内存预算。
///
/// 同一类预算由同一网关内的请求共享，不同网关之间互不影响。预算句柄保持轻量克隆，
/// 请求持有 RAII 租约，解析失败、超限或任务取消时都会自动归还。
#[derive(Clone)]
pub struct McpMemoryBudget {
    inner: Arc<McpMemoryBudgetInner>,
}

struct McpMemoryBudgetInner {
    limit: AtomicUsize,
    used: AtomicUsize,
}

impl Default for McpMemoryBudget {
    fn default() -> Self {
        Self::new(DEFAULT_MCP_MEMORY_LIMIT)
    }
}

impl Debug for McpMemoryBudget {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("McpMemoryBudget")
            .field("limit", &self.limit())
            .field("used", &self.used())
            .finish()
    }
}

impl McpMemoryBudget {
    /// 创建指定上限的独立预算，最小有效值为 1 KiB。
    pub fn new(limit: usize) -> Self {
        Self {
            inner: Arc::new(McpMemoryBudgetInner {
                limit: AtomicUsize::new(limit.max(1024)),
                used: AtomicUsize::new(0),
            }),
        }
    }

    /// 调整预算上限。降低上限不会强制回收已有租约。
    pub fn set_limit(&self, limit: usize) {
        self.inner.limit.store(limit.max(1024), Ordering::Relaxed);
    }

    /// 返回当前预算上限。
    pub fn limit(&self) -> usize {
        self.inner.limit.load(Ordering::Relaxed)
    }

    /// 返回当前已预留字节数。
    pub fn used(&self) -> usize {
        self.inner.used.load(Ordering::Relaxed)
    }

    /// 尝试预留字节并返回 RAII 租约。
    pub fn try_reserve(&self, bytes: usize) -> Option<McpMemoryReservation> {
        if bytes == 0 {
            return Some(McpMemoryReservation {
                budget: self.clone(),
                bytes: 0,
            });
        }
        let limit = self.inner.limit.load(Ordering::Relaxed);
        let mut current = self.inner.used.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(bytes)?;
            if next > limit {
                return None;
            }
            match self.inner.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(McpMemoryReservation {
                        budget: self.clone(),
                        bytes,
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    fn release(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut current = self.inner.used.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_sub(bytes);
            match self.inner.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }
}

/// MCP 内存预算 RAII 租约。
#[derive(Debug)]
pub struct McpMemoryReservation {
    budget: McpMemoryBudget,
    bytes: usize,
}

impl McpMemoryReservation {
    /// 在指定预算上创建零字节租约。
    pub fn new(budget: McpMemoryBudget) -> Self {
        Self { budget, bytes: 0 }
    }

    /// 尝试追加预留额度，失败时保持原租约不变。
    pub fn try_grow(&mut self, additional: usize) -> bool {
        if additional == 0 {
            return true;
        }
        let limit = self.budget.inner.limit.load(Ordering::Relaxed);
        let mut current = self.budget.inner.used.load(Ordering::Relaxed);
        loop {
            let Some(next) = current.checked_add(additional) else {
                return false;
            };
            if next > limit {
                return false;
            }
            match self.budget.inner.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.bytes = self.bytes.saturating_add(additional);
                    return true;
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// 立即归还当前租约的全部额度。
    pub fn clear(&mut self) {
        self.budget.release(self.bytes);
        self.bytes = 0;
    }

    /// 返回当前租约字节数。
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// 返回关联预算句柄。
    pub fn budget(&self) -> McpMemoryBudget {
        self.budget.clone()
    }
}

impl Default for McpMemoryReservation {
    fn default() -> Self {
        Self::new(McpMemoryBudget::default())
    }
}

impl Drop for McpMemoryReservation {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_grows_and_releases_on_drop() {
        let budget = McpMemoryBudget::new(4096);
        {
            let mut reservation = McpMemoryReservation::new(budget.clone());
            assert!(reservation.try_grow(1024));
            assert_eq!(reservation.bytes(), 1024);
            assert_eq!(budget.used(), 1024);
        }
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn budget_is_instance_scoped_and_rejects_overflow() {
        let first = McpMemoryBudget::new(1024);
        let second = McpMemoryBudget::new(1024);
        let _reservation = first.try_reserve(1024).expect("预算应足够");
        assert!(first.try_reserve(1).is_none());
        assert!(second.try_reserve(1).is_some());
    }
}
