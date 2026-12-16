use std::sync::Arc;

use async_trait::async_trait;
use nacos_sdk::api::naming::{NamingService, NamingServiceBuilder};
use tokio::sync::{OnceCell, watch};

use crate::client::InstanceSnapshot;
use crate::core::SubscribeBackend;
use crate::core::registry::WatchSender;
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};

use super::NACOS_OP_TIMEOUT;
use super::build_nacos_client_props;
use super::mapping::{NacosListener, map_nacos_instance};

/// Nacos 后端构造参数。
pub(super) struct NacosBackendParams {
    pub id: String,
    pub server_addr: String,
    pub namespace: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub group_name: String,
}

/// 单服务的已注册订阅条目：Nacos 监听器 + watch 发送端。
pub(super) struct NacosSubscription {
    listener: Arc<NacosListener>,
    tx: watch::Sender<InstanceSnapshot>,
}

impl WatchSender for NacosSubscription {
    fn sender(&self) -> &watch::Sender<InstanceSnapshot> {
        &self.tx
    }
}

/// Nacos SDK 协议后端：只保留 SDK 操作、超时与实例映射。
pub(super) struct NacosBackend {
    id: String,
    server_addr: String,
    namespace: Option<String>,
    username: Option<String>,
    password: Option<String>,
    group_name: String,
    service: OnceCell<NamingService>,
}

impl NacosBackend {
    /// 按参数对象构造后端；网络连接延迟到首个操作。
    pub(super) fn new(params: NacosBackendParams) -> Self {
        Self {
            id: params.id,
            server_addr: params.server_addr,
            namespace: params.namespace,
            username: params.username,
            password: params.password,
            group_name: params.group_name,
            service: OnceCell::new(),
        }
    }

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
                    .map_err(|_| {
                        DiscoveryError::timeout(
                            self.id.clone(),
                            "初始化 Nacos 服务发现客户端",
                            "连接超时(5s),服务端不可达,请检查地址与网络",
                        )
                    })?
                    .map_err(|error| {
                        DiscoveryError::unavailable(
                            self.id.clone(),
                            "初始化 Nacos 服务发现客户端",
                            format!("{error:?}"),
                        )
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
            DiscoveryError::timeout(self.id.clone(), "拉取实例", "Nacos 拉取实例超时(5s)")
        })?
        .map_err(|error| {
            DiscoveryError::unavailable(
                self.id.clone(),
                "拉取实例",
                format!("Nacos 拉取实例失败: {error:?}"),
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
        const MAX_PAGES: i32 = 200;
        let naming = self.naming_service().await?.clone();
        let mut all = Vec::new();
        let mut page = 1;
        loop {
            if page > MAX_PAGES {
                log::warn!(
                    "Nacos 源 [{}] 服务列表分页达到上限 ({} 页)，提前截断返回当前 {} 个服务",
                    self.id,
                    MAX_PAGES,
                    all.len()
                );
                break;
            }
            let list = tokio::time::timeout(
                NACOS_OP_TIMEOUT,
                naming.get_service_list(page, PAGE_SIZE, Some(self.group_name.clone())),
            )
            .await
            .map_err(|_| {
                DiscoveryError::timeout(
                    self.id.clone(),
                    "拉取服务列表",
                    format!(
                        "Nacos 拉取服务列表超时({:?}),服务端不可达",
                        NACOS_OP_TIMEOUT
                    ),
                )
            })?
            .map_err(|error| {
                DiscoveryError::unavailable(
                    self.id.clone(),
                    "拉取服务列表",
                    format!("Nacos 拉取服务列表失败: {error:?}"),
                )
            })?;
            let names = list.0;
            let page_len = names.len();
            all.extend(names);
            if page_len < PAGE_SIZE as usize {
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
            Ok(Err(error)) => Err(DiscoveryError::unavailable(
                self.id.clone(),
                "订阅服务",
                format!("Nacos 订阅服务变动失败: {error:?}"),
            )),
            Err(_) => Err(DiscoveryError::timeout(
                self.id.clone(),
                "订阅服务",
                format!(
                    "Nacos 订阅服务 [{}] 超时({:?}),服务端不可达",
                    service_name, NACOS_OP_TIMEOUT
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
            DiscoveryError::timeout(
                self.id.clone(),
                "取消订阅",
                format!(
                    "Nacos 取消订阅 [{}] 超时({:?}),服务端不可达",
                    service_name, NACOS_OP_TIMEOUT
                ),
            )
        })?
        .map_err(|error| {
            DiscoveryError::unavailable(
                self.id.clone(),
                "取消订阅",
                format!("Nacos 取消订阅 [{}] 失败: {error:?}", service_name),
            )
        })
    }
}
