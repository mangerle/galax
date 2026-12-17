use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nacos_sdk::api::props::{CacheKind, ClientProps};
use tokio::sync::watch;

use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::core::SubscribeSource;
use crate::{DiscoveryResult, ServiceInstance};

mod backend;
mod mapping;

use backend::{NacosBackend, NacosBackendParams};

/// 构造 Nacos 客户端公共属性（`ClientProps`）并返回是否需要启用 HTTP 认证插件。
///
/// # 设计原理（Why）
/// - 关闭 SDK 默认的 `naming_push_empty_protection`：SDK 会丢弃全部实例不健康/权重为 0
///   或空列表的推送，导致最后一个实例下线时网关收不到空快照并继续使用陈旧实例。
///   空列表与异常推送的语义改由 `NacosListener` 根据 `instances` 是否为 `Some` 判定：
///   `Some([])` / 全部被过滤属于合法空快照，应清空 LB；`None` 属于异常推送，忽略即可。
/// - 关闭 SDK 磁盘缓存（`CacheKind::None`）：网关默认不从磁盘缓存启动，磁盘缓存只会在
///   每次实例推送时额外触发全量实例 JSON 序列化与文件写入，显著放大频繁上下线的 CPU
///   与 IO 开销；改用内存缓存后不改变订阅语义。
///
/// # 权衡
/// 进程重启后 SDK 无法从本地磁盘缓存恢复上次快照；网关当前未开启 `load_cache_at_start`，
/// 重启后仍以 Nacos 实时拉取结果为准，因此该能力本来就不在运行契约内。
pub fn build_nacos_client_props(
    server_addr: String,
    namespace: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> (ClientProps, bool) {
    let spec = galax_model::NacosClientSpec {
        server_addr: &server_addr,
        namespace: namespace.as_deref(),
        group: None,
        username: username.as_deref(),
        password: password.as_deref(),
    };
    let mut props = ClientProps::new()
        .server_addr(spec.cleaned_server_addr())
        .naming_push_empty_protection(false)
        .cache_kind(CacheKind::None);
    if let Some(ns) = spec.namespace {
        props = props.namespace(ns.to_string());
    }
    if let Some(user) = spec.username {
        props = props.auth_username(user.to_string());
    }
    if let Some(pass) = spec.password {
        props = props.auth_password(pass.to_string());
    }
    (props, spec.has_auth())
}

/// 网络操作超时：SDK 内部 gRPC 连接重试（指数退避、无超时上限）同样作用于
/// subscribe/unsubscribe/get_service_list 等操作——服务端不可达时这些调用会
/// 无限挂起，阻塞数据面懒加载与控制面事件循环。
const NACOS_OP_TIMEOUT: Duration = Duration::from_secs(5);

/// `NacosDiscoveryClient` 构造参数。
pub struct NacosDiscoveryParams {
    pub id: String,
    pub server_addr: String,
    pub namespace: Option<String>,
    pub group_name: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

/// Nacos 服务发现客户端。
///
/// 订阅注册、并发首建、零接收端自动退订与停机全部由 [`SubscribeSource`] 承担；
/// 本类型只保留 Nacos SDK 后端装配与对外契约转发。
pub struct NacosDiscoveryClient {
    source: SubscribeSource<NacosBackend>,
}

impl NacosDiscoveryClient {
    /// 构造 Nacos 发现客户端。
    ///
    /// 构造阶段不建立网络连接：NamingService 在首次查询或订阅时惰性创建并重试，
    /// 使 Nacos 暂时不可达不会导致发现源从复合客户端中永久缺失。
    pub fn new(params: NacosDiscoveryParams) -> Self {
        let NacosDiscoveryParams {
            id,
            server_addr,
            namespace,
            group_name,
            username,
            password,
        } = params;
        let group_name = galax_model::NacosClientSpec {
            server_addr: "",
            namespace: None,
            group: group_name.as_deref(),
            username: None,
            password: None,
        }
        .effective_group();

        let backend = Arc::new(NacosBackend::new(NacosBackendParams {
            id: id.clone(),
            server_addr,
            namespace,
            username,
            password,
            group_name,
        }));
        Self {
            source: SubscribeSource::new(id, "Nacos", backend),
        }
    }
}

#[async_trait]
impl DiscoveryQuery for NacosDiscoveryClient {
    fn client_name(&self) -> &str {
        self.source.client_name()
    }

    fn client_id(&self) -> &str {
        self.source.client_id()
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        self.source.get_instances(service_name).await
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        self.source.get_services().await
    }
}

#[async_trait]
impl DiscoveryClient for NacosDiscoveryClient {
    async fn dispose(&self) -> DiscoveryResult<()> {
        self.source.dispose().await
    }

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        self.source.watch_service(service_name).await
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        self.source.unwatch_service(service_name).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructor_does_not_require_reachable_server() {
        let client = NacosDiscoveryClient::new(NacosDiscoveryParams {
            id: "n1".to_string(),
            server_addr: "http://127.0.0.1:1".to_string(),
            namespace: None,
            group_name: None,
            username: None,
            password: None,
        });

        assert_eq!(client.client_name(), "Nacos");
        assert_eq!(client.client_id(), "n1");
    }
}
