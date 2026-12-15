use std::borrow::Cow;
use std::collections::HashMap;

use async_trait::async_trait;
use tokio::sync::watch;

use super::registry::WatchSender;
use crate::client::InstanceSnapshot;
use crate::{DiscoveryResult, ServiceInstance};

/// 拉取型发现源单次拉取结果。
///
/// 保留 `Unchanged` 分支用于协议层可低成本判定无变更的场景（如 Eureka 的
/// `apps_hashcode` 未变化），避免对全量实例表重复做快照重建与广播。
#[derive(Debug)]
pub(crate) enum PullOutcome {
    /// 协议层判定远端内容未变化。
    Unchanged,
    /// 远端当前全量服务实例表。
    Updated(HashMap<String, Vec<ServiceInstance>>),
}

/// 拉取型发现源后端契约。
///
/// 只负责一次协议拉取与字段映射；调度周期、退避、快照提交与订阅广播由
/// [`SourceCore`](super::SourceCore) 统一承担。DNS、Eureka 等定时拉取型源
/// 只需实现本契约。
#[async_trait]
pub(crate) trait PullBackend: Send + Sync {
    /// 执行一次拉取。
    ///
    /// # Errors
    /// 网络、超时、协议解析或字段映射失败时返回领域错误。
    async fn pull(&self) -> DiscoveryResult<PullOutcome>;
}

/// 订阅型后端返回的订阅条目，必须能提供快照发送端供注册表判断接收端数量。
pub(crate) trait SubscriptionEntry: WatchSender + Send + Sync + 'static {}

impl<T> SubscriptionEntry for T where T: WatchSender + Send + Sync + 'static {}

/// 订阅型发现源协议后端契约。
///
/// 只负责远端取数、订阅注册与退订；并发首建、失败回滚、零接收端清理与停机
/// 全部由 [`SubscribeSource`](super::SubscribeSource) 统一承担。
#[async_trait]
pub(crate) trait SubscribeBackend: Send + Sync + 'static {
    /// 远端订阅条目类型（通常持有 SDK listener 与快照发送端）。
    type Entry: SubscriptionEntry;

    /// 首次订阅前拉取当前健康实例。
    ///
    /// # Errors
    /// 远端不可达、超时或映射失败时返回领域错误。
    async fn fetch_service(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>>;

    /// 拉取当前分组下的全部服务名。
    ///
    /// # Errors
    /// 远端不可达、超时或分页失败时返回领域错误。
    async fn list_services(&self) -> DiscoveryResult<Vec<String>>;

    /// 注册远端监听；后续变更由监听器通过 `tx` 推送。
    ///
    /// # Errors
    /// 订阅注册失败或超时时返回领域错误。
    async fn subscribe(
        &self,
        service_name: &str,
        tx: watch::Sender<InstanceSnapshot>,
    ) -> DiscoveryResult<Self::Entry>;

    /// 注销远端监听。
    ///
    /// # Errors
    /// 退订失败或超时时返回领域错误。
    async fn unsubscribe(&self, service_name: &str, entry: &Self::Entry) -> DiscoveryResult<()>;
}

/// 发现源的服务名作用域。
#[derive(Debug, Clone)]
pub(crate) enum ServiceScope {
    /// 负责全部服务（Static、Eureka、Nacos）。
    All,
    /// 只负责单个服务（DNS 的 `service_name` 与解析域名解耦）。
    Single(String),
}

impl ServiceScope {
    /// 判断规范化后的服务名是否由当前源负责。
    pub(crate) fn contains(&self, service_name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Single(only) => only == service_name,
        }
    }

    /// 返回单服务作用域下的服务名，用于错误描述。
    pub(crate) fn single_name(&self) -> Option<&str> {
        match self {
            Self::All => None,
            Self::Single(name) => Some(name),
        }
    }
}

/// 服务名规范化策略。
///
/// Eureka 协议的服务名大小写不敏感，统一小写后作为缓存键与订阅键，
/// 避免同一服务因调用方大小写不同而生成多份快照与监听。
#[derive(Debug, Clone, Copy)]
pub(crate) enum ServiceNamePolicy {
    /// 保持调用方原始服务名。
    Identity,
    /// 统一转换为小写。
    Lowercase,
}

impl ServiceNamePolicy {
    /// 返回规范化后的服务名。
    pub(crate) fn normalize<'a>(&self, service_name: &'a str) -> Cow<'a, str> {
        match self {
            Self::Identity => Cow::Borrowed(service_name),
            Self::Lowercase => Cow::Owned(service_name.to_lowercase()),
        }
    }
}
