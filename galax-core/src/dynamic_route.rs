use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;

use galax_discovery::DiscoveryClient;

use crate::engine::Gateway;

/// 路由动态自发现后台同步服务。
///
/// 定时轮询服务发现,把「当前微服务名集合」**全量替换**给 [`Gateway`],
/// 由 [`Gateway::replace_discovered_services`] 内部与配置源路由合并、原子重建。
/// 本服务不再自己构建路由或修改插件缓存——那部分职责已收敛到 [`Gateway`]。
pub struct DynamicRouteDiscoveryService {
    gateway: Arc<Gateway>,
    discovery_client: Arc<dyn DiscoveryClient>,
}

impl DynamicRouteDiscoveryService {
    /// 构造一个新的 DynamicRouteDiscoveryService 实例
    pub fn new(gateway: Arc<Gateway>, discovery_client: Arc<dyn DiscoveryClient>) -> Self {
        Self {
            gateway,
            discovery_client,
        }
    }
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
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        // 第一次 tick 瞬间完成
        interval.tick().await;

        let mut last_services: HashSet<String> = HashSet::new();

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    // 1. 从服务发现中异步拉取最新的微服务名称列表
                    let services = match self.discovery_client.get_services().await {
                        Ok(list) => list,
                        Err(e) => {
                            log::error!("动态路由定时获取微服务列表失败: {:?}", e);
                            continue;
                        }
                    };

                    let current_services: HashSet<String> = services.into_iter().collect();

                    // 2. 差异化前置检查:若微服务列表没有实际变化,直接跳过下游合并逻辑,零性能损耗
                    if current_services == last_services {
                        continue;
                    }

                    log::info!(
                        "动态路由检测到微服务列表有变动 (之前数: {}, 当前数: {}),推送至网关进行合并重建...",
                        last_services.len(),
                        current_services.len()
                    );

                    // 3. 委托给 Gateway 完成「与配置源路由合并 + 原子重建」的合并职责
                    // 名称为 replace_* 表明这是「全量替换」,而非增量添加:
                    // 每次刷新都把 discovered 集合重置为当前服务发现拉到的全量。
                    self.gateway.replace_discovered_services(current_services.clone()).await;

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
