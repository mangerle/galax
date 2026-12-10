use std::any::{Any, TypeId};
use std::collections::HashMap;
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

struct BodyMemoryBudgetInner {
    limit: AtomicUsize,
    used: AtomicUsize,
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
                limit: AtomicUsize::new(bytes.max(1024)),
                used: AtomicUsize::new(0),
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
        if self.bytes == 0 {
            return;
        }
        let mut current = self.budget.inner.used.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_sub(self.bytes);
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
    }
}

/// 插件实例内的 Body 预算句柄。
///
/// 构建上下文在实例创建后注入预算；使用读写锁是为了让插件保持 `Send + Sync`，
/// 临界区仅执行一次克隆，不参与请求热路径的预算计数。
#[derive(Debug, Default)]
pub struct BodyBudgetCell {
    budget: std::sync::RwLock<BodyMemoryBudget>,
}

impl BodyBudgetCell {
    /// 替换为当前网关实例预算。
    pub fn set(&self, budget: BodyMemoryBudget) {
        *self
            .budget
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = budget;
    }

    /// 克隆当前预算句柄。
    pub fn get(&self) -> BodyMemoryBudget {
        self.budget
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
/// 插件运行上下文除显式服务端点解析器外，还允许注入按类型唯一实例资源，例如响应缓存池。
/// 使用 `TypeId` 查找避免 `galax-plugin-api` 反向依赖具体插件实现，同时保持资源生命周期
/// 与所属网关一致，彻底消除跨网关共享的进程级单例。
#[derive(Clone, Default)]
pub struct PluginBuildContext {
    service_resolver: Option<Arc<dyn ServiceEndpointResolver>>,
    body_budget: Option<BodyMemoryBudget>,
    resources: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl PluginBuildContext {
    /// 使用可选服务端点解析器构造构建上下文。
    pub fn new(service_resolver: Option<Arc<dyn ServiceEndpointResolver>>) -> Self {
        Self {
            service_resolver,
            body_budget: None,
            resources: HashMap::new(),
        }
    }

    /// 注入当前网关实例共享的 Body 缓冲预算。
    pub fn with_body_budget(mut self, budget: BodyMemoryBudget) -> Self {
        self.body_budget = Some(budget);
        self
    }

    /// 注入一个按具体类型唯一的实例资源。
    pub fn with_resource<T>(mut self, resource: Arc<T>) -> Self
    where
        T: Any + Send + Sync,
    {
        self.resources.insert(TypeId::of::<T>(), resource);
        self
    }

    /// 返回 Body 预算；未显式注入时创建仅属于该上下文的独立默认预算。
    pub fn body_budget(&self) -> BodyMemoryBudget {
        self.body_budget.clone().unwrap_or_default()
    }

    /// 按具体类型读取实例资源。
    pub fn resource<T>(&self) -> Option<Arc<T>>
    where
        T: Any + Send + Sync,
    {
        self.resources
            .get(&TypeId::of::<T>())
            .cloned()
            .and_then(|resource| resource.downcast::<T>().ok())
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
    fn test_context_resource_round_trip() {
        #[derive(Debug, PartialEq)]
        struct Resource(u32);
        let context = PluginBuildContext::default().with_resource(Arc::new(Resource(7)));
        assert_eq!(
            context.resource::<Resource>().as_deref(),
            Some(&Resource(7))
        );
    }
}
