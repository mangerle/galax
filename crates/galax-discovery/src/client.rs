use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::watch;

use crate::{DiscoveryResult, ServiceInstance};

/// 不可变服务实例快照：全链路通过引用计数共享，避免控制面逐层深拷贝 `ServiceInstance`。
pub type InstanceSnapshot = Arc<[Arc<ServiceInstance>]>;

/// 发现源只读查询契约。
///
/// # 设计原理（Why）
/// 数据面消费订阅流，运行态/管理面只做一次性查询，二者对一致性与实时性的要求不同。
/// 将查询能力独立为 [`DiscoveryQuery`]，运行态视图只依赖最小只读接口，不需要获得
/// `watch`、`unwatch` 与 `dispose` 等生命周期能力。
///
/// # 语义约定
/// - 快照型源（Static、DNS、Eureka）的 `get_instances` 读取本地权威快照；
/// - 订阅型源（Nacos）保持实时远端查询语义；
/// - `get_instances` 是 best-effort 当前视图，不承诺与 `watch_service` 返回的
///   最新快照严格处于同一时刻；需要强一致时一律使用 `watch_service`。
#[async_trait]
pub trait DiscoveryQuery: Send + Sync {
    /// 发现源名称，例如 `"Static"`、`"Nacos"`、`"Dns"`、`"Eureka"`。
    fn client_name(&self) -> &str;

    /// 发现源唯一标识，对应 `DiscoveryConfig` 的 `id`，用于运行期增删定位。
    fn client_id(&self) -> &str;

    /// 获取指定服务的当前可用实例列表。
    ///
    /// 聚合实现可返回部分成功结果：至少一个子源成功即返回并集，仅当全部失败
    /// 才返回错误。需要强一致的调用方应使用订阅流。
    ///
    /// # Errors
    /// 所有适用子源均失败或发现源已停机时返回领域错误。
    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>>;

    /// 获取注册中心上所有微服务的名称列表。
    ///
    /// 聚合实现采用严格语义：任一子源失败即返回错误，避免调用方把不完整集合
    /// 误当作完整服务目录。
    ///
    /// # Errors
    /// 任一子源查询失败或发现源已停机时返回领域错误。
    async fn get_services(&self) -> DiscoveryResult<Vec<String>>;

    /// 获取所有微服务名称及其来源类型（服务名 -> 来源客户端名称）。
    ///
    /// 该方法面向运行态展示，采用 best-effort 语义：聚合实现可忽略单个源失败，
    /// 返回当前可用部分的来源映射；需要完整集合时调用 [`get_services`](Self::get_services)。
    /// 默认实现基于 [`get_services`](Self::get_services) 展开。
    async fn get_services_with_source(&self) -> DiscoveryResult<Vec<(String, String)>> {
        let services = self.get_services().await?;
        let name = self.client_name().to_string();
        Ok(services
            .into_iter()
            .map(|service| (service, name.clone()))
            .collect())
    }
}

/// 服务发现生命周期与订阅契约（基于 `tokio::sync::watch` 通道推送最新实例快照）。
///
/// # 设计原理（Why）
/// 以 `watch::Receiver<InstanceSnapshot>` 取代传统的回调函数 + `SubscriptionToken`：
/// - 单槽最新值覆写语义天然具备背压安全性，慢消费端自动合并中间抖动；
/// - 消除跨层回调闭包捕获引发的循环引用与同步重入死锁风险；
/// - 接收端 `Drop` 后发送端自动感知关闭（`receiver_count() == 0`），彻底简化退订状态机。
#[async_trait]
pub trait DiscoveryClient: DiscoveryQuery {
    /// 优雅释放资源（断开长连接、注销远端订阅等），运行期从复合源移除或停机时调用。
    ///
    /// 实现必须幂等，且在返回后拒绝后续查询与订阅。
    async fn dispose(&self) -> DiscoveryResult<()> {
        Ok(())
    }

    /// 判断当前发现源是否支持/负责指定服务名（默认返回 `true`）。
    ///
    /// 单服务作用域的发现源（如 `DnsDiscoveryClient`）应覆写此方法，仅对绑定服务返回 `true`。
    fn supports_service(&self, _service_name: &str) -> bool {
        true
    }

    /// 订阅指定服务的实例快照变更流。
    ///
    /// 返回的 `watch::Receiver` 内已预置最新初始快照，调用方通过 `rx.changed().await`
    /// 接收后续增量推送。
    ///
    /// # 生命周期契约
    /// - 客户端处于活跃状态且订阅有效期间，实现必须持有发送端并保持通道打开；
    ///   子源断线、初始拉取失败恢复与子源增删替换均由发现层内部吸收并继续推送最新快照；
    /// - 通道关闭（`rx.changed()` 返回 `Err`）属于终态信号，表示客户端已停机或订阅已被
    ///   撤销，调用方不得重试重新订阅，应释放本地订阅并按需重新建立；
    /// - 禁止返回一个发送端已销毁的通道，否则调用方会把“源不支持订阅”误判为持续断线重连。
    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>>;

    /// 取消对指定服务的变更订阅（当下游接收端全部释放后调用，用于回收远程监听资源）。
    async fn unwatch_service(&self, _service_name: &str) -> DiscoveryResult<()> {
        Ok(())
    }
}

#[async_trait]
impl<T: DiscoveryQuery + ?Sized> DiscoveryQuery for Arc<T> {
    fn client_name(&self) -> &str {
        (**self).client_name()
    }

    fn client_id(&self) -> &str {
        (**self).client_id()
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        (**self).get_instances(service_name).await
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        (**self).get_services().await
    }

    async fn get_services_with_source(&self) -> DiscoveryResult<Vec<(String, String)>> {
        (**self).get_services_with_source().await
    }
}

#[async_trait]
impl<T: DiscoveryClient + ?Sized> DiscoveryClient for Arc<T> {
    async fn dispose(&self) -> DiscoveryResult<()> {
        (**self).dispose().await
    }

    fn supports_service(&self, service_name: &str) -> bool {
        (**self).supports_service(service_name)
    }

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        (**self).watch_service(service_name).await
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        (**self).unwatch_service(service_name).await
    }
}
