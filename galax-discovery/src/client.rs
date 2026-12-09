use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::watch;

use crate::{DiscoveryResult, ServiceInstance};

/// 不可变服务实例快照：全链路通过引用计数共享，避免控制面逐层深拷贝 `ServiceInstance`。
pub type InstanceSnapshot = Arc<[Arc<ServiceInstance>]>;

/// 服务发现客户端特征（基于 `tokio::sync::watch` 通道推送最新实例快照）。
///
/// # 设计原理（Why）
/// 以 `watch::Receiver<InstanceSnapshot>` 取代传统的回调函数 + `SubscriptionToken`：
/// - 单槽最新值覆写语义天然具备背压安全性，慢消费端自动合并中间抖动；
/// - 消除跨层回调闭包捕获引发的循环引用与同步重入死锁风险；
/// - 接收端 `Drop` 后发送端自动感知关闭（`receiver_count() == 0`），彻底简化退订状态机。
#[async_trait]
pub trait DiscoveryClient: Send + Sync {
    /// 客户端名称，例如 `"Static"`、`"Nacos"`、`"Dns"`、`"Eureka"`。
    fn client_name(&self) -> &str;

    /// 客户端唯一标识，对应 `DiscoveryConfig` 的 `id`，用于运行期增删定位。
    fn client_id(&self) -> &str;

    /// 优雅释放资源（断开长连接、注销远端订阅等），运行期从复合源移除或停机时调用。
    async fn dispose(&self) -> DiscoveryResult<()> {
        Ok(())
    }

    /// 获取指定服务的可用物理实例列表。
    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>>;

    /// 获取注册中心上所有微服务的名称列表。
    async fn get_services(&self) -> DiscoveryResult<Vec<String>>;

    /// 获取所有微服务名称及其来源类型（服务名 -> 来源客户端名称）。
    async fn get_services_with_source(&self) -> DiscoveryResult<Vec<(String, String)>> {
        let services = self.get_services().await?;
        let name = self.client_name().to_string();
        Ok(services.into_iter().map(|s| (s, name.clone())).collect())
    }

    /// 判断当前发现源是否支持/负责指定服务名（默认返回 `true`）。
    ///
    /// 单服务作用域的发现源（如 `DnsDiscoveryClient`）应覆写此方法，仅对绑定服务返回 `true`。
    fn supports_service(&self, _service_name: &str) -> bool {
        true
    }

    /// 订阅指定服务的实例快照变更流。
    ///
    /// 返回的 `watch::Receiver` 内已预置最新初始快照，调用方通过 `rx.changed().await` 接收后续增量推送。
    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        let initial: InstanceSnapshot = self
            .get_instances(service_name)
            .await?
            .into_iter()
            .map(Arc::new)
            .collect::<Vec<_>>()
            .into();
        let (_tx, rx) = watch::channel(initial);
        Ok(rx)
    }

    /// 取消对指定服务的变更订阅（当下游接收端全部释放后调用，用于回收远程监听资源）。
    async fn unwatch_service(&self, _service_name: &str) -> DiscoveryResult<()> {
        Ok(())
    }
}

#[async_trait]
impl<T: DiscoveryClient + ?Sized> DiscoveryClient for Arc<T> {
    fn client_name(&self) -> &str {
        (**self).client_name()
    }
    fn client_id(&self) -> &str {
        (**self).client_id()
    }
    async fn dispose(&self) -> DiscoveryResult<()> {
        (**self).dispose().await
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
