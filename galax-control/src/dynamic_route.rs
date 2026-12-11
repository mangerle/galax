use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use galax_discovery::CompositeDiscoveryClient;
use galax_runtime_api::ControlPlaneRuntime;

/// 监听服务发现变更事件与低频兜底轮询，衍生 `/<service>/**` 兜底路由的后台循环。
///
/// 由 [`crate::control_plane::ControlPlaneService`] 在共享控制面运行时内驱动，
/// 监听 `gateway.shutdown_token()` 优雅退出。
///
/// - **事件唤醒**：发现源增删变更时通过 `service_change_notifier` 秒级唤醒刷新；
/// - **低频兜底**：每 30 秒执行一次兜底轮询并按发现源维度容错合并，
///   单个发现源临时失败时仅保留该源上次已知服务集合，不误删已生效路由。
pub(crate) async fn run_dynamic_route_loop(
    runtime: Arc<dyn ControlPlaneRuntime>,
    discovery_client: Arc<CompositeDiscoveryClient>,
) {
    log::info!("动态路由同步任务已启动");
    let shutdown = runtime.shutdown_token();
    let change_notify = discovery_client.service_change_notifier();

    let mut interval = tokio::time::interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;

    let mut per_source_services: HashMap<String, HashSet<String>> = HashMap::new();
    let mut last_services: HashSet<String> = HashSet::new();

    loop {
        tokio::select! {
            _ = change_notify.notified() => {}
            _ = interval.tick() => {}
            _ = shutdown.cancelled() => {
                log::info!("动态路由同步任务收到优雅停机信号，退出");
                break;
            }
        }

        let outcomes = tokio::select! {
            res = discovery_client.get_services_by_source() => res,
            _ = shutdown.cancelled() => {
                log::info!("动态路由同步任务在拉取服务列表期间收到优雅停机信号，退出");
                break;
            }
        };
        let active_ids: HashSet<String> = outcomes.iter().map(|(id, _)| id.clone()).collect();
        per_source_services.retain(|id, _| active_ids.contains(id));

        for (id, res) in outcomes {
            match res {
                Ok(list) => {
                    per_source_services.insert(id, list.into_iter().collect());
                }
                Err(e) => {
                    log::warn!(
                        "动态路由定时获取发现源 [id={}] 服务列表失败（保留该源旧集合）: {:?}",
                        id,
                        e
                    );
                }
            }
        }

        let mut current_services = HashSet::new();
        for set in per_source_services.values() {
            current_services.extend(set.iter().cloned());
        }
        if current_services == last_services {
            continue;
        }

        log::info!(
            "动态路由检测到微服务列表有变动 (之前数: {}, 当前数: {}),推送至网关进行合并重建...",
            last_services.len(),
            current_services.len()
        );

        let ok = runtime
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
}
