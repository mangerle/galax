use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 默认全局 Body 缓冲内存预算上限（128MB），跨所有 Body 缓冲插件共享，
/// 防止多插件串联或高并发上传大请求体时聚合内存失控引发 OOM。
const DEFAULT_GLOBAL_BODY_MEMORY_LIMIT: usize = 128 * 1024 * 1024;

static GLOBAL_BODY_LIMIT: AtomicUsize = AtomicUsize::new(DEFAULT_GLOBAL_BODY_MEMORY_LIMIT);
static GLOBAL_BODY_USED: AtomicUsize = AtomicUsize::new(0);

/// 全局 Body 缓冲内存预算控制器（基于无锁 CAS 原子预留与 RAII 归还）。
pub struct BodyMemoryBudget;

impl BodyMemoryBudget {
    /// 动态设置全局 Body 缓冲内存上限（字节）。
    pub fn set_limit(bytes: usize) {
        GLOBAL_BODY_LIMIT.store(bytes.max(1024), Ordering::Relaxed);
    }

    /// 读取当前全局已占用的 Body 缓冲字节数。
    pub fn used_bytes() -> usize {
        GLOBAL_BODY_USED.load(Ordering::Relaxed)
    }

    /// 尝试从全局预算中原子预留 `bytes` 字节；超限返回 `false`。
    #[inline]
    pub fn try_reserve(bytes: usize) -> bool {
        if bytes == 0 {
            return true;
        }
        let limit = GLOBAL_BODY_LIMIT.load(Ordering::Relaxed);
        let mut current = GLOBAL_BODY_USED.load(Ordering::Relaxed);
        loop {
            let Some(next) = current.checked_add(bytes) else {
                return false;
            };
            if next > limit {
                return false;
            }
            match GLOBAL_BODY_USED.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// 释放已归还的 `bytes` 字节配额（饱和减法防下溢）。
    #[inline]
    pub fn release(bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut current = GLOBAL_BODY_USED.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_sub(bytes);
            match GLOBAL_BODY_USED.compare_exchange_weak(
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

/// 服务发现/负载均衡端点解析抽象：供 `TrafficMirror` 等异步插件解析 `lb://service` 目标。
pub trait ServiceEndpointResolver: Send + Sync {
    /// 根据服务名与 TLS 标识选择一个健康实例并返回完整基地址（如 `http://10.0.0.1:8080`）。
    fn resolve_service_base_url(&self, service: &str, is_tls: bool) -> Option<String>;
}

/// 插件构建上下文。
///
/// 运行期依赖（如服务发现/负载均衡解析器）在创建插件实例时显式注入，插件自行持有
/// 对应句柄。相比进程级全局注册，该模型天然隔离多网关实例与并行测试，且插件生命周期
/// 与所属网关严格一致。
#[derive(Clone, Default)]
pub struct PluginBuildContext {
    service_resolver: Option<Arc<dyn ServiceEndpointResolver>>,
}

impl PluginBuildContext {
    /// 使用可选服务端点解析器构造构建上下文。
    pub fn new(service_resolver: Option<Arc<dyn ServiceEndpointResolver>>) -> Self {
        Self { service_resolver }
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
        let before = BodyMemoryBudget::used_bytes();
        assert!(BodyMemoryBudget::try_reserve(1024));
        assert!(BodyMemoryBudget::used_bytes() >= before + 1024);
        BodyMemoryBudget::release(1024);
        assert_eq!(BodyMemoryBudget::used_bytes(), before);
    }
}
