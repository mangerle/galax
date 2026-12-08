use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use galax_core::Gateway;
use galax_discovery::{CompositeDiscoveryClient, DiscoveryClient};

/// 定时轮询服务发现并衍生 `/<service>/**` 兜底路由的后台循环。
///
/// 由 [`crate::control_plane::ControlPlaneService`] 在共享控制面运行时内驱动，
/// 监听 `gateway.shutdown_token()` 优雅退出。
pub(crate) async fn run_dynamic_route_loop(
    gateway: Arc<Gateway>,
    discovery_client: Arc<CompositeDiscoveryClient>,
) {
    log::info!("动态路由同步任务已启动");
    let shutdown = gateway.shutdown_token();

    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;

    let mut last_services: HashSet<String> = HashSet::new();

    loop {
        tokio::select! {
            _ = interval.tick() => {
                let services = match discovery_client.get_services().await {
                    Ok(list) => list,
                    Err(e) => {
                        log::error!("动态路由定时获取微服务列表失败: {:?}", e);
                        continue;
                    }
                };

                let current_services: HashSet<String> = services.into_iter().collect();
                if current_services == last_services {
                    continue;
                }

                log::info!(
                    "动态路由检测到微服务列表有变动 (之前数: {}, 当前数: {}),推送至网关进行合并重建...",
                    last_services.len(),
                    current_services.len()
                );

                let ok = gateway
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
            _ = shutdown.cancelled() => {
                log::info!("动态路由同步任务收到优雅停机信号，退出");
                break;
            }
        }
    }
}
