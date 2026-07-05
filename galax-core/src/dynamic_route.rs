use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;

use galax_config::DiscoveryConfig;
use galax_discovery::{
    CompositeDiscoveryClient, DiscoveryClient, NacosDiscoveryClient, StaticDiscoveryClient,
};
use galax_lb::LoadBalancerRegistry;

use crate::engine::Gateway;

/// 路由动态自发现 + 服务发现客户端注入后台服务。
///
/// 职责:
/// 1. 在 Pingora Runtime 内构造 [`CompositeDiscoveryClient`] 并注入 [`LoadBalancerRegistry`]
///    (Nacos NamingService 长连接依赖 Runtime,必须在 Pingora Runtime 构造);
/// 2. 若开启 `dynamic_route`,定时轮询服务发现,把「微服务名集合」全量替换给
///    [`Gateway`],由其与配置源路由合并、原子重建,生成 `/<service>/**` 兜底路由。
///
/// 无论 `dynamic_route` 是否开启,职责 1 都会执行——`lb_registry` 的懒加载依赖它。
/// `dynamic_route=false` 时仅注入客户端、不衍生兜底路由。
pub struct DynamicRouteDiscoveryService {
    gateway: Arc<Gateway>,
    lb_registry: Arc<LoadBalancerRegistry>,
    discovery_configs: Vec<DiscoveryConfig>,
    /// 是否开启服务发现衍生的兜底路由自动同步
    dynamic_route: bool,
}

impl DynamicRouteDiscoveryService {
    pub fn new(
        gateway: Arc<Gateway>,
        lb_registry: Arc<LoadBalancerRegistry>,
        discovery_configs: Vec<DiscoveryConfig>,
        dynamic_route: bool,
    ) -> Self {
        Self {
            gateway,
            lb_registry,
            discovery_configs,
            dynamic_route,
        }
    }
}

/// 从配置列表构建服务发现融合客户端。
/// 由 [`DynamicRouteDiscoveryService`] 在 Pingora Runtime 内调用,
/// 确保底层 Nacos NamingService 长连接由 Pingora Runtime 持续驱动。
async fn build_discovery_client(
    configs: &[DiscoveryConfig],
) -> anyhow::Result<Arc<CompositeDiscoveryClient>> {
    let mut clients: Vec<Box<dyn DiscoveryClient>> = vec![];

    for disc_cfg in configs {
        match disc_cfg {
            DiscoveryConfig::Static { services } => {
                log::info!(
                    "正在从配置加载本地静态发现源，已载入静态服务数：{}",
                    services.len()
                );
                let static_client = Arc::new(StaticDiscoveryClient::new(services.clone()));
                clients.push(Box::new(static_client) as Box<dyn DiscoveryClient>);
            }
            DiscoveryConfig::Nacos {
                server_addr,
                namespace,
                group,
                username,
                password,
            } => {
                log::info!(
                    "正在初始化 Nacos 动态发现源: server_addr={}, namespace={}, group={}, 认证={}",
                    server_addr,
                    namespace.as_deref().unwrap_or("public"),
                    group.as_deref().unwrap_or("DEFAULT_GROUP"),
                    username.is_some()
                );
                let nacos_client = Arc::new(
                    NacosDiscoveryClient::new(
                        server_addr.clone(),
                        namespace.clone(),
                        group.clone(),
                        username.clone(),
                        password.clone(),
                    )
                    .await?,
                );
                clients.push(Box::new(nacos_client) as Box<dyn DiscoveryClient>);
            }
        }
    }

    Ok(Arc::new(CompositeDiscoveryClient::new(clients)))
}

#[async_trait]
impl Service for DynamicRouteDiscoveryService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("动态路由同步服务已启动");

        // 1. 构造 discovery_client 并注入 lb_registry(总是执行,lb 懒加载依赖它)
        let discovery_client = match build_discovery_client(&self.discovery_configs).await {
            Ok(c) => c,
            Err(e) => {
                log::error!("构造服务发现客户端失败,服务退出: {:?}", e);
                return;
            }
        };
        self.lb_registry
            .set_discovery_client(discovery_client.clone());
        log::info!("已注入 discovery_client 到 LoadBalancerRegistry");

        // 2. 未开启衍生兜底路由:仅完成注入,等待停机
        if !self.dynamic_route {
            log::info!("dynamic_route 未开启,跳过兜底路由衍生,仅保留 discovery_client 注入");
            let _ = shutdown.changed().await;
            log::info!("动态路由同步服务收到优雅停机信号,退出");
            return;
        }

        let mut interval = tokio::time::interval(Duration::from_secs(5));
        // 第一次 tick 瞬间完成
        interval.tick().await;

        let mut last_services: HashSet<String> = HashSet::new();

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    // 从服务发现拉取最新微服务名称列表
                    let services = match discovery_client.get_services().await {
                        Ok(list) => list,
                        Err(e) => {
                            log::error!("动态路由定时获取微服务列表失败: {:?}", e);
                            continue;
                        }
                    };

                    let current_services: HashSet<String> = services.into_iter().collect();

                    // 差异化前置检查:无变化则跳过,零性能损耗
                    if current_services == last_services {
                        continue;
                    }

                    log::info!(
                        "动态路由检测到微服务列表有变动 (之前数: {}, 当前数: {}),推送至网关进行合并重建...",
                        last_services.len(),
                        current_services.len()
                    );

                    // 委托给 Gateway 完成「与配置源路由合并 + 原子重建」
                    // replace_* 表明这是「全量替换」,而非增量添加
                    self.gateway.replace_discovered_services(current_services.clone());

                    last_services = current_services;
                }
                _ = shutdown.changed() => {
                    log::info!("动态路由接收到优雅停机信号,动态路由同步服务优雅退出");
                    break;
                }
            }
        }
    }

    fn name(&self) -> &str {
        "DynamicRouteDiscoveryService"
    }
}
