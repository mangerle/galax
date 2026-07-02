use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use galax_discovery::DiscoveryClient;
use galax_router::{RouteRegistry, RouteDefinition, PluginDefinition};
use crate::engine::{Gateway, build_plugin_cache};
use async_trait::async_trait;
use pingora::services::Service;
use pingora::server::ShutdownWatch;

/// 路由动态自发现后台同步服务。
/// 定时检测微服务发现端的节点服务列表变化，并在后台静默重构路由匹配前缀树 and 插件执行链。
pub struct DynamicRouteDiscoveryService {
    gateway: Arc<Gateway>,
    discovery_client: Arc<dyn DiscoveryClient>,
    base_routes: Vec<RouteDefinition>,
    global_plugins: Vec<PluginDefinition>,
}

impl DynamicRouteDiscoveryService {
    /// 构造一个新的 RouteDiscoveryService 实例
    pub fn new(
        gateway: Arc<Gateway>,
        discovery_client: Arc<dyn DiscoveryClient>,
        base_routes: Vec<RouteDefinition>,
        global_plugins: Vec<PluginDefinition>,
    ) -> Self {
        Self {
            gateway,
            discovery_client,
            base_routes,
            global_plugins,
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

                    // 2. 差异化前置检查：若微服务列表没有实际变化，直接跳过重构逻辑，零性能损耗
                    if current_services == last_services {
                        continue;
                    }

                    log::info!(
                        "动态路由检测到微服务列表有变动 (之前数: {}, 当前数: {})，开始后台重建路由匹配树...",
                        last_services.len(),
                        current_services.len()
                    );

                    // 3. 构建合并后的全新路由定义列表
                    let mut new_routes = self.base_routes.clone();
                    for svc in &current_services {
                        let target_uri = format!("lb://{}", svc);
                        // 避免和配置文件中的显式路由规则冲突
                        if !new_routes.iter().any(|r| r.uri == target_uri) {
                            let dynamic_route_id = format!("dynamic-{}-route", svc);
                            new_routes.push(RouteDefinition {
                                id: dynamic_route_id,
                                uri: target_uri,
                                predicates: vec![
                                    galax_router::Predicate::Path(format!("/{}/**", svc))
                                ],
                                plugins: vec![],
                                strip_prefix: Some(1),
                                strip_index: None,
                            });
                        }
                    }

                    // 4. 重构高性能路由匹配前缀树
                    let new_registry = match RouteRegistry::new(new_routes) {
                        Ok(reg) => reg,
                        Err(e) => {
                            log::error!("动态路由重建 RouteRegistry 前缀树失败: {:?}", e);
                            continue;
                        }
                    };

                    // 5. 重构插件执行链缓存
                    let new_cache = build_plugin_cache(&new_registry, &self.global_plugins);

                    // 6. 后台重构完成，整体打包为 GatewayState 进行原子更新，确保网关状态绝对一致
                    let new_state = crate::engine::GatewayState {
                        route_registry: Arc::new(new_registry),
                        plugin_cache: Arc::new(new_cache),
                    };
                    self.gateway.state.store(Arc::new(new_state));

                    log::info!("动态路由成功原子热更新网关路由与插件执行链！");
                    last_services = current_services;
                }
                _ = shutdown.changed() => {
                    log::info!("动态路由接收到优雅停机信号，动态路由同步服务优雅退出");
                    break;
                }
            }
        }
    }

    fn name(&self) -> &str {
        "DynamicRouteDiscoveryService"
    }
}
