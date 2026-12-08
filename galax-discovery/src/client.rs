use crate::ServiceInstance;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

/// 不可变服务实例快照：全链路通过引用计数共享，避免控制面逐层深拷贝 `ServiceInstance`。
pub type InstanceSnapshot = Arc<[Arc<ServiceInstance>]>;

/// 统一的服务发现变更回调类型。
pub type DiscoveryCallback = Arc<dyn Fn(InstanceSnapshot) + Send + Sync + 'static>;

/// 订阅身份句柄:由 [`DiscoveryClient::subscribe`] 生成并返回的唯一标识。
///
/// 回调按句柄身份存储后,[`DiscoveryClient::unsubscribe`] 只注销与句柄匹配的
/// 订阅——驱逐的异步退订与懒加载的新订阅并发时,不会误删新订阅的回调。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriptionToken(u64);

impl SubscriptionToken {
    /// 生成全局唯一的新句柄(单调递增计数器,Relaxed 即可:仅要求互不相同)。
    pub(crate) fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed))
    }
}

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

    /// 判断当前发现源是否支持/负责指定服务名（默认返回 `true`）。
    ///
    /// 单服务作用域的发现源（如 `DnsDiscoveryClient`）应覆写此方法，仅对绑定服务返回 `true`，
    /// 避免复合客户端广播订阅时产生跨服务拒绝日志与无效等待。
    fn supports_service(&self, _service_name: &str) -> bool {
        true
    }

    /// 订阅服务实例的变动。当发生变化时，调用 callback 将最新实例列表回传。
    ///
    /// 返回本次订阅的[身份句柄](SubscriptionToken):调用方须保存该句柄,
    /// 退订时传给 [`unsubscribe`](Self::unsubscribe) 精确注销自己的订阅,
    /// 避免按服务名整体删除误伤并发注册的新订阅。
    async fn subscribe(
        &self,
        service_name: &str,
        callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        let _ = service_name;
        let _ = callback;
        Ok(SubscriptionToken::new())
    }

    /// 取消指定服务的订阅(LB 被策略驱逐重建时调用,注销回调防泄漏)。
    /// 仅注销与 `token` 身份匹配的订阅;句柄不存在时幂等返回。
    /// 默认空实现;Nacos 应注销注册中心推送,Static 应移除对应回调。
    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        let _ = service_name;
        let _ = token;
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
    fn supports_service(&self, service_name: &str) -> bool {
        (**self).supports_service(service_name)
    }
    async fn subscribe(
        &self,
        service_name: &str,
        callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        (**self).subscribe(service_name, callback).await
    }
    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        (**self).unsubscribe(service_name, token).await
    }
}
