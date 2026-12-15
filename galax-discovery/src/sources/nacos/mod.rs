use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nacos_sdk::api::naming::{NamingService, NamingServiceBuilder};
use nacos_sdk::api::props::ClientProps;
use tokio::sync::{OnceCell, watch};

use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::core::registry::WatchSender;
use crate::core::{SubscribeBackend, SubscribeSource};
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};

mod mapping;

use mapping::{NacosListener, map_nacos_instance};

/// 构造 Nacos 客户端公共属性（`ClientProps`）并返回是否需要启用 HTTP 认证插件。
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
    let mut props = ClientProps::new().server_addr(spec.cleaned_server_addr());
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

/// 单服务的已注册订阅条目：Nacos 监听器 + watch 发送端。
struct NacosSubscription {
    listener: Arc<NacosListener>,
    tx: watch::Sender<InstanceSnapshot>,
}

impl WatchSender for NacosSubscription {
    fn sender(&self) -> &watch::Sender<InstanceSnapshot> {
        &self.tx
    }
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

        let backend = Arc::new(NacosBackend {
            id: id.clone(),
            server_addr,
            namespace,
            username,
            password,
            group_name,
            service: OnceCell::new(),
        });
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

/// Nacos SDK 协议后端：只保留 SDK 操作、超时与实例映射。
struct NacosBackend {
    id: String,
    server_addr: String,
    namespace: Option<String>,
    username: Option<String>,
    password: Option<String>,
    group_name: String,
    service: OnceCell<NamingService>,
}

impl NacosBackend {
    /// 惰性创建 NamingService；失败后下一次调用会重新尝试。
    async fn naming_service(&self) -> DiscoveryResult<&NamingService> {
        self.service
            .get_or_try_init(|| async {
                let (props, has_auth) = build_nacos_client_props(
                    self.server_addr.clone(),
                    self.namespace.clone(),
                    self.username.clone(),
                    self.password.clone(),
                );
                let mut builder = NamingServiceBuilder::new(props);
                if has_auth {
                    // 启用 Nacos HTTP 认证插件（官方 SDK 要求显式开启，否则用户名密码不生效）。
                    builder = builder.enable_auth_plugin_http();
                }
                // Nacos 服务端不可达时，SDK 内部 gRPC 连接重试会使 build() 长时间挂起，
                // 阻塞控制面事件循环；5 秒超时后视为不可达并允许下次重试。
                tokio::time::timeout(NACOS_OP_TIMEOUT, builder.build())
                    .await
                    .map_err(|_| DiscoveryError::OperationFailed {
                        source_id: self.id.clone(),
                        operation: "初始化 Nacos 服务发现客户端".to_string(),
                        details: "连接超时(5s),服务端不可达,请检查地址与网络".to_string(),
                    })?
                    .map_err(|error| DiscoveryError::OperationFailed {
                        source_id: self.id.clone(),
                        operation: "初始化 Nacos 服务发现客户端".to_string(),
                        details: format!("{error:?}"),
                    })
            })
            .await
    }
}

#[async_trait]
impl SubscribeBackend for NacosBackend {
    type Entry = NacosSubscription;

    async fn fetch_service(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        let naming = self.naming_service().await?.clone();
        let instances = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            naming.select_instances(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                true,
                true,
            ),
        )
        .await
        .map_err(|_| {
            DiscoveryError::from_anyhow(
                self.id.clone(),
                "拉取实例",
                anyhow::anyhow!("Nacos 拉取实例超时(5s)"),
            )
        })?
        .map_err(|error| {
            DiscoveryError::from_anyhow(
                self.id.clone(),
                "拉取实例",
                anyhow::anyhow!("Nacos 拉取实例失败: {:?}", error),
            )
        })?;

        // 与推送回调（NacosListener::event）同一过滤口径：enabled + healthy。
        // 两条路径口径不一致时，同一个服务会在拉取与推送之间来回翻转实例集合。
        Ok(instances
            .into_iter()
            .filter(|instance| instance.enabled && instance.healthy)
            .filter_map(|instance| map_nacos_instance(instance, service_name, &self.group_name))
            .collect())
    }

    async fn list_services(&self) -> DiscoveryResult<Vec<String>> {
        const PAGE_SIZE: i32 = 1000;
        let naming = self.naming_service().await?.clone();
        let mut all = Vec::new();
        let mut page = 1;
        loop {
            let list = tokio::time::timeout(
                NACOS_OP_TIMEOUT,
                naming.get_service_list(page, PAGE_SIZE, Some(self.group_name.clone())),
            )
            .await
            .map_err(|_| {
                DiscoveryError::from_anyhow(
                    self.id.clone(),
                    "拉取服务列表",
                    anyhow::anyhow!(
                        "Nacos 拉取服务列表超时({:?}),服务端不可达",
                        NACOS_OP_TIMEOUT
                    ),
                )
            })?
            .map_err(|error| {
                DiscoveryError::from_anyhow(
                    self.id.clone(),
                    "拉取服务列表",
                    anyhow::anyhow!("Nacos 拉取服务列表失败: {:?}", error),
                )
            })?;
            let names = list.0;
            all.extend(names.iter().cloned());
            if names.len() < PAGE_SIZE as usize {
                break;
            }
            page += 1;
        }
        Ok(all)
    }

    async fn subscribe(
        &self,
        service_name: &str,
        tx: watch::Sender<InstanceSnapshot>,
    ) -> DiscoveryResult<Self::Entry> {
        let naming = self.naming_service().await?.clone();
        let listener = Arc::new(NacosListener {
            service_name: service_name.to_string(),
            group_name: self.group_name.clone(),
            tx: tx.clone(),
        });
        let subscription = tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            naming.subscribe(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                listener.clone(),
            ),
        )
        .await;

        match subscription {
            Ok(Ok(())) => Ok(NacosSubscription { listener, tx }),
            Ok(Err(error)) => Err(DiscoveryError::from_anyhow(
                self.id.clone(),
                "订阅服务",
                anyhow::anyhow!("Nacos 订阅服务变动失败: {:?}", error),
            )),
            Err(_) => Err(DiscoveryError::from_anyhow(
                self.id.clone(),
                "订阅服务",
                anyhow::anyhow!(
                    "Nacos 订阅服务 [{}] 超时({:?}),服务端不可达",
                    service_name,
                    NACOS_OP_TIMEOUT
                ),
            )),
        }
    }

    async fn unsubscribe(&self, service_name: &str, entry: &Self::Entry) -> DiscoveryResult<()> {
        let naming = self.naming_service().await?.clone();
        tokio::time::timeout(
            NACOS_OP_TIMEOUT,
            naming.unsubscribe(
                service_name.to_string(),
                Some(self.group_name.clone()),
                Vec::new(),
                entry.listener.clone(),
            ),
        )
        .await
        .map_err(|_| {
            DiscoveryError::from_anyhow(
                self.id.clone(),
                "取消订阅",
                anyhow::anyhow!(
                    "Nacos 取消订阅 [{}] 超时({:?}),服务端不可达",
                    service_name,
                    NACOS_OP_TIMEOUT
                ),
            )
        })?
        .map_err(|error| {
            DiscoveryError::from_anyhow(
                self.id.clone(),
                "取消订阅",
                anyhow::anyhow!("Nacos 取消订阅 [{}] 失败: {:?}", service_name, error),
            )
        })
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
