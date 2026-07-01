use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use crate::instance::ServiceInstance;

/// 服务发现客户端特征。
#[async_trait]
pub trait DiscoveryClient: Send + Sync {
    /// 客户端名称，例如 "Static"、"Nacos"
    fn client_name(&self) -> &str;
    
    /// 获取指定服务的可用物理实例列表。
    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>>;
    
    /// 获取注册中心上所有微服务的名称列表。
    async fn get_services(&self) -> Result<Vec<String>>;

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
}

#[async_trait]
impl<T: DiscoveryClient + ?Sized> DiscoveryClient for Arc<T> {
    fn client_name(&self) -> &str {
        (**self).client_name()
    }
    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        (**self).get_instances(service_name).await
    }
    async fn get_services(&self) -> Result<Vec<String>> {
        (**self).get_services().await
    }
    async fn subscribe(
        &self,
        service_name: &str,
        callback: Arc<dyn Fn(Vec<ServiceInstance>) + Send + Sync + 'static>,
    ) -> Result<()> {
        (**self).subscribe(service_name, callback).await
    }
}
