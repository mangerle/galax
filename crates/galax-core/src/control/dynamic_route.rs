use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::Gateway;
use galax_discovery::CompositeDiscoveryClient;

/// 监听服务发现变更事件与低频兜底轮询，衍生 `/<service>/**` 兜底路由的后台循环。
///
/// 由 [`crate::control_plane::ControlPlaneService`] 在共享控制面运行时内驱动，
/// 监听 `gateway.shutdown_token()` 优雅退出。
///
/// - **事件唤醒**：发现源增删变更时通过 `service_change_notifier` 立即唤醒刷新；
/// - **兜底轮询**：按配置的 `poll_interval`（默认 1 秒）执行兜底轮询并按发现源维度
///   容错合并，覆盖 Nacos SDK 不提供服务列表级推送、实例订阅尚未建立时的服务级
///   增删发现；单个发现源临时失败时仅保留该源上次已知服务集合，不误删已生效路由。
///
/// # 设计原理（Why）
/// 实例级变更在订阅建立后由 Nacos gRPC 推送事件驱动，时延为毫秒级；服务列表级变更
/// 在 Nacos Rust SDK 0.8 中没有订阅 API，只能通过轮询 `get_services` 感知，因此将
/// 轮询间隔收敛为可配置的秒级参数，在控制面请求压力与路由生效延迟之间权衡。
pub(crate) async fn run_dynamic_route_loop(
    runtime: Arc<Gateway>,
    discovery_client: Arc<CompositeDiscoveryClient>,
    poll_interval: Duration,
) {
    log::info!("动态路由同步任务已启动，兜底轮询间隔: {:?}", poll_interval);
    let shutdown = runtime.shutdown_token();
    let change_notify = discovery_client.service_change_notifier();

    let mut interval = tokio::time::interval(poll_interval);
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
        let active_ids: HashSet<&str> = outcomes.iter().map(|(id, _)| id.as_str()).collect();
        let before_source_count = per_source_services.len();
        per_source_services.retain(|id, _| active_ids.contains(id.as_str()));
        let mut sources_changed = per_source_services.len() != before_source_count;

        for (id, res) in outcomes {
            match res {
                Ok(list) => {
                    let next_services: HashSet<String> = list.into_iter().collect();
                    if per_source_services.get(&id) != Some(&next_services) {
                        per_source_services.insert(id, next_services);
                        sources_changed = true;
                    }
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

        // 高频秒级兜底轮询下无变更时必须避免每秒重建全量服务并集：
        // 各源服务集合均未变化且源列表未增删时直接进入下一轮等待。
        if !sources_changed {
            continue;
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

#[cfg(test)]
mod tests {
    use super::*;
    use galax_discovery::{DiscoveryClient, StaticDiscoveryClient};
    use galax_model::{RuntimeConfig, ServiceInstance, TimeoutConfig};

    fn instance(service_name: &str, port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: format!("127.0.0.1#{port}#{service_name}"),
            service_name: service_name.to_string(),
            ip: "127.0.0.1".to_string(),
            port,
            metadata: HashMap::new(),
            weight: 100,
            sni_host: None,
        }
    }

    async fn wait_route_count(gateway: &Gateway, expected: usize) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while gateway.route_count() != expected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("等待动态路由数收敛超时");
    }

    #[tokio::test]
    async fn dynamic_route_loop_detects_service_add_and_remove_within_poll_interval() {
        let gateway = Arc::new(
            Gateway::new(RuntimeConfig::default(), TimeoutConfig::default(), None)
                .expect("创建网关失败"),
        );
        let static_client = Arc::new(StaticDiscoveryClient::new(
            "static-dynamic-route-test".to_string(),
            HashMap::from([("svc-a".to_string(), vec![instance("svc-a", 18080)])]),
        ));
        gateway
            .discovery_client()
            .add_client(static_client.clone() as Arc<dyn DiscoveryClient>)
            .await;
        let loop_handle = tokio::spawn(run_dynamic_route_loop(
            gateway.clone(),
            gateway.discovery_client(),
            Duration::from_millis(20),
        ));

        // 发现源接入触发 service_change_notify 立即刷新
        wait_route_count(&gateway, 1).await;

        // 仅更新静态发现源数据（不触发 Composite 通知），验证兜底轮询按配置间隔感知服务增删
        static_client
            .update_config(HashMap::from([
                ("svc-a".to_string(), vec![instance("svc-a", 18080)]),
                ("svc-b".to_string(), vec![instance("svc-b", 18081)]),
            ]))
            .await;
        wait_route_count(&gateway, 2).await;

        static_client
            .update_config(HashMap::from([(
                "svc-b".to_string(),
                vec![instance("svc-b", 18081)],
            )]))
            .await;
        wait_route_count(&gateway, 1).await;

        gateway.shutdown();
        tokio::time::timeout(Duration::from_secs(1), loop_handle)
            .await
            .expect("动态路由循环应响应停机信号退出")
            .expect("动态路由循环任务不应 panic");
    }
}
