use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 单个网关实例的 Body 缓冲内存预算。
///
/// 预算通过引用计数句柄在插件间共享，每个网关、并行测试或嵌入式实例都拥有独立计数，
/// 不再使用进程级静态原子变量。`BodyMemoryReservation` 负责在请求结束或解析失败时
/// 自动归还额度，保证所有异常路径都不会泄漏预算。
#[derive(Clone)]
pub struct BodyMemoryBudget {
    inner: Arc<BodyMemoryBudgetInner>,
}

#[repr(align(64))]
struct PaddedAtomicUsize(AtomicUsize);

impl std::ops::Deref for PaddedAtomicUsize {
    type Target = AtomicUsize;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

struct BodyMemoryBudgetInner {
    /// 只读为主的上限与高频写 `used` 分别独占 64 字节缓存行，避免多核伪共享。
    limit: PaddedAtomicUsize,
    used: PaddedAtomicUsize,
}

impl Default for BodyMemoryBudget {
    fn default() -> Self {
        Self::new(128 * 1024 * 1024)
    }
}

impl std::fmt::Debug for BodyMemoryBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BodyMemoryBudget")
            .field("limit", &self.limit_bytes())
            .field("used", &self.used_bytes())
            .finish()
    }
}

impl BodyMemoryBudget {
    /// 创建指定上限的独立预算，最小有效值为 1 KiB。
    pub fn new(bytes: usize) -> Self {
        Self {
            inner: Arc::new(BodyMemoryBudgetInner {
                limit: PaddedAtomicUsize(AtomicUsize::new(bytes.max(1024))),
                used: PaddedAtomicUsize(AtomicUsize::new(0)),
            }),
        }
    }

    /// 动态调整当前实例的预算上限。降低上限不会强制回收已有预留。
    pub fn set_limit(&self, bytes: usize) {
        self.inner.limit.store(bytes.max(1024), Ordering::Relaxed);
    }

    /// 返回当前实例已占用的字节数。
    pub fn used_bytes(&self) -> usize {
        self.inner.used.load(Ordering::Relaxed)
    }

    /// 返回当前实例的预算上限。
    pub fn limit_bytes(&self) -> usize {
        self.inner.limit.load(Ordering::Relaxed)
    }

    /// 尝试预留字节额度并返回 RAII 租约。
    pub fn try_reserve(&self, bytes: usize) -> Option<BodyMemoryReservation> {
        if bytes == 0 {
            return Some(BodyMemoryReservation {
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
                    return Some(BodyMemoryReservation {
                        budget: self.clone(),
                        bytes,
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

/// Body 预算 RAII 租约。
#[derive(Debug)]
pub struct BodyMemoryReservation {
    budget: BodyMemoryBudget,
    bytes: usize,
}

impl BodyMemoryReservation {
    /// 在指定预算上创建零字节租约。
    pub fn new(budget: BodyMemoryBudget) -> Self {
        Self { budget, bytes: 0 }
    }

    /// 返回租约当前占用的字节数。
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// 立即归还全部额度并保留预算句柄，供收集器 reset 后继续复用。
    pub fn clear(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let bytes = self.bytes;
        let mut current = self.budget.inner.used.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_sub(bytes);
            match self.budget.inner.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.bytes = 0;
    }

    /// 将租约额度收缩到指定字节数，归还超出部分（用于批量预留后在结果确定时校准实际占用）。
    pub fn shrink_to(&mut self, target: usize) {
        if target >= self.bytes {
            return;
        }
        let release = self.bytes - target;
        let mut current = self.budget.inner.used.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_sub(release);
            match self.budget.inner.used.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.bytes = target;
    }

    /// 追加预留额度，失败时保持原租约不变。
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
}

impl Drop for BodyMemoryReservation {
    fn drop(&mut self) {
        self.clear();
    }
}

/// 插件实例内的 Body 预算句柄。
///
/// 构建上下文在实例创建后注入预算；使用 `OnceLock` 实现无锁只读获取，
/// 彻底消除请求热路径上的 `RwLock::read()` 开销。
#[derive(Debug, Default, Clone)]
pub struct BodyBudgetCell {
    budget: std::sync::OnceLock<BodyMemoryBudget>,
}

impl BodyBudgetCell {
    /// 写入当前网关实例预算（仅在构建上下文注入时设置一次）。
    pub fn set(&self, budget: BodyMemoryBudget) {
        let _ = self.budget.set(budget);
    }

    /// 无锁获取当前预算句柄；未显式注入时复用共享默认预算实例，避免每次新建 `Arc`。
    #[inline]
    pub fn get(&self) -> BodyMemoryBudget {
        static DEFAULT_BODY_BUDGET: std::sync::OnceLock<BodyMemoryBudget> =
            std::sync::OnceLock::new();
        self.budget
            .get()
            .unwrap_or_else(|| DEFAULT_BODY_BUDGET.get_or_init(BodyMemoryBudget::default))
            .clone()
    }
}

/// 服务发现/负载均衡端点解析抽象：供 `TrafficMirror` 等异步插件解析 `lb://service` 目标。
pub trait ServiceEndpointResolver: Send + Sync {
    /// 根据服务名与 TLS 标识选择一个健康实例并返回完整基地址（如 `http://10.0.0.1:8080`）。
    fn resolve_service_base_url(&self, service: &str, is_tls: bool) -> Option<String>;
}

/// 网关实例级插件资源容器。
///
/// 显式承载当前网关实例的服务端点解析器、全局 Body 内存预算与共享响应缓存池，
/// 保持资源生命周期与所属网关一致，彻底消除 `TypeId`/`Any` 运行时类型擦除胶水。
#[derive(Clone, Default)]
pub struct PluginBuildContext {
    service_resolver: Option<Arc<dyn ServiceEndpointResolver>>,
    body_budget: Option<BodyMemoryBudget>,
    response_cache: Option<Arc<crate::ResponseCachePool>>,
}

impl PluginBuildContext {
    /// 使用可选服务端点解析器构造构建上下文。
    pub fn new(service_resolver: Option<Arc<dyn ServiceEndpointResolver>>) -> Self {
        Self {
            service_resolver,
            body_budget: None,
            response_cache: None,
        }
    }

    /// 注入当前网关实例共享的 Body 缓冲预算。
    pub fn with_body_budget(mut self, budget: BodyMemoryBudget) -> Self {
        self.body_budget = Some(budget);
        self
    }

    /// 注入当前网关实例共享的响应缓存池。
    pub fn with_response_cache(mut self, pool: Arc<crate::ResponseCachePool>) -> Self {
        self.response_cache = Some(pool);
        self
    }

    /// 返回 Body 预算；未显式注入时创建仅属于该上下文的独立默认预算。
    pub fn body_budget(&self) -> BodyMemoryBudget {
        self.body_budget.clone().unwrap_or_default()
    }

    /// 读取注入的网关实例共享响应缓存池。
    pub fn response_cache(&self) -> Option<Arc<crate::ResponseCachePool>> {
        self.response_cache.clone()
    }

    /// 返回注入的服务端点解析器句柄。
    pub fn service_resolver(&self) -> Option<Arc<dyn ServiceEndpointResolver>> {
        self.service_resolver.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_body_memory_budget_reserve_and_release() {
        let budget = BodyMemoryBudget::new(4096);
        {
            let mut reservation = budget.try_reserve(1024).expect("预算应足够");
            assert_eq!(budget.used_bytes(), 1024);
            assert!(reservation.try_grow(1024));
            assert_eq!(reservation.bytes(), 2048);
            assert_eq!(budget.used_bytes(), 2048);
        }
        assert_eq!(budget.used_bytes(), 0);
    }

    #[test]
    fn test_body_memory_budget_is_instance_scoped() {
        let first = BodyMemoryBudget::new(1024);
        let second = BodyMemoryBudget::new(1024);
        let _reservation = first.try_reserve(1024).expect("首个预算应成功");
        assert_eq!(first.used_bytes(), 1024);
        assert_eq!(second.used_bytes(), 0);
        assert!(first.try_reserve(1).is_none());
        assert!(second.try_reserve(1).is_some());
    }

    #[test]
    fn test_context_response_cache_round_trip() {
        let pool = Arc::new(crate::ResponseCachePool::new(1024, 4));
        let context = PluginBuildContext::default().with_response_cache(pool.clone());
        assert!(Arc::ptr_eq(
            context
                .response_cache()
                .as_ref()
                .expect("响应缓存池应已注入"),
            &pool
        ));
    }
}
