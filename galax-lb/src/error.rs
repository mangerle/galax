use galax_discovery::DiscoveryError;
use thiserror::Error;

/// 负载均衡器注册表领域错误。
///
/// 该类型保留懒加载失败所处的明确阶段，使上层能够区分“依赖尚未注入”“发现源订阅失败”
/// 与“并发回收或替换导致的预期中止”，避免用字符串错误丢失可匹配语义。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum LoadBalancerRegistryError {
    /// 网关尚未注入服务发现客户端。
    #[error("服务 [{service_name}] 无法创建负载均衡器：服务发现客户端尚未注入")]
    DiscoveryClientMissing { service_name: String },
    /// 建立服务实例 watch 失败。
    #[error("服务 [{service_name}] 建立实例变更订阅失败: {source}")]
    DiscoveryWatchFailed {
        service_name: String,
        #[source]
        source: DiscoveryError,
    },
    /// 初始化过程中该服务的 cell 已被回收或替换。
    #[error("服务 [{service_name}] 的负载均衡器初始化期间已被回收或替换")]
    RemovedDuringInitialization { service_name: String },
}

/// 负载均衡器注册表统一结果类型。
pub type LoadBalancerRegistryResult<T> = Result<T, LoadBalancerRegistryError>;
