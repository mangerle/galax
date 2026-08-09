use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;

use galax_core::Gateway;
use galax_discovery::{CompositeDiscoveryClient, DiscoveryClient};
use galax_lb::LoadBalancerRegistry;

/// 路由自发现后台服务。
///
/// 职责:
/// 1. 在 Pingora Runtime 内构造**空** [`CompositeDiscoveryClient`] 并注入
///    [`LoadBalancerRegistry`](lb 懒加载依赖它);实际 discovery 源由 ConfigStore
///    统一管理,经 [`Gateway::sync_discovery_sources`] 全量同步加入 Composite。
///    启动配置(gateway.yaml 的 discovery 段)作为 ConfigStore 种子首次写入,
///    之后统一由控制台增删改,消除"启动配置源 vs ConfigStore 源共存"。
/// 2. 若开启 `dynamic_route`,定时轮询服务发现,把「微服务名集合」全量替换给
///    [`Gateway`],由其与配置源路由合并、原子重建,生成 `/<service>/**` 兜底路由。
///
/// 无论 `dynamic_route` 是否开启,职责 1 都会执行。
pub struct DynamicRouteDiscoveryService {
    gateway: Arc<Gateway>,
    lb_registry: Arc<LoadBalancerRegistry>,
    /// 是否开启服务发现衍生的兜底路由自动同步
    dynamic_route: bool,
    /// 本服务使用的 tokio worker 数(来自 gateway.yaml 的 background_threads)
    background_threads: usize,
}

impl DynamicRouteDiscoveryService {
    pub fn new(
        gateway: Arc<Gateway>,
        lb_registry: Arc<LoadBalancerRegistry>,
        dynamic_route: bool,
        background_threads: usize,
    ) -> Self {
        Self {
            gateway,
            lb_registry,
            dynamic_route,
            background_threads,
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

        // 1. 注入空 Composite(discovery 源由 ConfigStore 管理经 sync_discovery_sources 加入)
        let discovery_client = Arc::new(CompositeDiscoveryClient::new(vec![]));
        self.lb_registry
            .set_discovery_client(discovery_client.clone());
        log::info!("已注入空 discovery_client 到 LoadBalancerRegistry");

        // 2. 触发一次同步:把 ConfigStore 已加载的 discovery 源加入 Composite。
        //    ConfigStoreService 可能尚未 apply(base_config 为空,同步无源);
        //    其 apply_dynamic 时会再次同步,二者幂等。
        //    走加锁入口:sync_discovery_sources 本身不持 state_mutex,锁外调用
        //    会与 apply_dynamic 的临界区交错(check-then-act 竞态,见 engine 注释)。
        self.gateway.sync_discovery_sources_safe().await;

        // 3. 未开启衍生兜底路由:仅完成注入,等待停机
        if !self.dynamic_route {
            log::info!("dynamic_route 未开启,跳过兜底路由衍生,仅保留 discovery_client 注入");
            let _ = shutdown.changed().await;
            log::info!("动态路由同步服务收到优雅停机信号,退出");
            return;
        }

        let mut interval = tokio::time::interval(Duration::from_secs(5));
        // 轮次耗时超过 5s(发现客户端拉取慢/重建耗时)时,默认 Burst 行为会让
        // 下次 tick 立即返回(补偿被跳过的 tick):若每轮都超时,循环退化为
        // 背靠背连续执行、无任何休眠——重建风暴 + CPU 满载。Skip 跳过错过的
        // tick,保持 5s 节拍(与 HealthCheckService 同口径,见其注释)。
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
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
                    // replace_* 表明这是「全量替换」,而非增量添加。
                    // 仅当重建成功时才更新去重基线:失败(配置态证书/插件错误、
                    // 服务名含 matchit 非法字符等)时保留旧基线,下轮 5s 轮询
                    // 服务集未变也会重试自愈——无条件更新会让失败条件永远
                    // 不再触发重建,直到服务集变化或配置事件。
                    let ok = self
                        .gateway
                        .replace_discovered_services(current_services.clone())
                        .await;
                    if ok {
                        last_services = current_services;
                    } else {
                        log::warn!(
                            "动态路由重建失败,保留去重基线,下轮轮询将重试 (服务数: {})",
                            current_services.len()
                        );
                    }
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

    /// 控制面服务线程数取自 gateway.yaml 的 `background_threads`:覆盖全局
    /// pingora.threads(4),否则每个服务都占 4 线程,线程数被服务数成倍放大。
    fn threads(&self) -> Option<usize> {
        Some(self.background_threads)
    }
}
