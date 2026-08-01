use crate::ServiceInstance;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

/// 服务发现客户端特征。
#[async_trait]
pub trait DiscoveryClient: Send + Sync {
    /// 客户端名称，例如 "Static"、"Nacos"
    fn client_name(&self) -> &str;

    /// 客户端唯一标识，对应 `DiscoveryConfig` 的 `id`，用于运行期增删定位。
    fn client_id(&self) -> &str;

    /// 优雅释放资源(断开长连接、注销订阅等)，运行期从 Composite 移除时调用。
    /// 默认空实现;Static 无需关心，Nacos 等带长连接的客户端应覆盖。
    async fn dispose(&self) -> Result<()> {
        Ok(())
    }

    /// 获取指定服务的可用物理实例列表。
    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>>;

    /// 获取注册中心上所有微服务的名称列表。
    async fn get_services(&self) -> Result<Vec<String>>;

    /// 获取所有微服务名称及其来源类型(服务名 -> 来源客户端名称)。
    ///
    /// 单源客户端默认所有服务均来自自身;[`CompositeDiscoveryClient`] 重写为遍历子客户端,
    /// 以每个服务首次出现的子客户端名称标记其来源,供控制台展示服务发现类型。
    async fn get_services_with_source(&self) -> Result<Vec<(String, String)>> {
        let services = self.get_services().await?;
        let name = self.client_name().to_string();
        Ok(services.into_iter().map(|s| (s, name.clone())).collect())
    }

    /// 订阅服务实例的变动。当发生变化时，调用 callback 将最新实例列表回传。
    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<()> {
        let _ = service_name;
        let _ = callback;
        Ok(())
    }

    /// 取消指定服务的订阅(LB 被策略驱逐重建时调用,注销回调防泄漏)。
    /// 默认空实现;Nacos 应注销注册中心推送,Static 应移除回调。
    async fn unsubscribe(&self, service_name: &str) -> Result<()> {
        let _ = service_name;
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
    async fn dispose(&self) -> Result<()> {
        (**self).dispose().await
    }
    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        (**self).get_instances(service_name).await
    }
    async fn get_services(&self) -> Result<Vec<String>> {
        (**self).get_services().await
    }
    async fn get_services_with_source(&self) -> Result<Vec<(String, String)>> {
        (**self).get_services_with_source().await
    }
    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<()> {
        (**self).subscribe(service_name, callback).await
    }
    async fn unsubscribe(&self, service_name: &str) -> Result<()> {
        (**self).unsubscribe(service_name).await
    }
}
