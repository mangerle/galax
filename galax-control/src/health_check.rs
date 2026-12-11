use std::sync::Arc;
use std::time::Duration;

use galax_lb::LoadBalancerRegistry;
use galax_runtime_api::ControlPlaneRuntime;

/// 定期遍历 `LoadBalancerRegistry` 执行主动健康检查的后台循环。
///
/// 全局 tick 间隔为 1 秒；各服务实际检查间隔由 `ServiceLoadBalancer` 内部按秒精准门控，
/// 未到间隔的服务毫秒级跳过，避免 5s 粗粒度对齐导致的探测延迟。
pub(crate) async fn run_health_check_loop(
    runtime: Arc<dyn ControlPlaneRuntime>,
    lb_registry: Arc<LoadBalancerRegistry>,
) {
    log::info!("健康检查后台任务已启动");
    let shutdown = runtime.shutdown_token();

    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.tick().await;
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = interval.tick() => {
                tokio::select! {
                    _ = lb_registry.run_all_health_checks() => {}
                    _ = shutdown.cancelled() => {
                        log::info!("健康检查后台任务在探测期间收到优雅停机信号，退出");
                        break;
                    }
                }
            }
            _ = shutdown.cancelled() => {
                log::info!("健康检查后台任务收到优雅停机信号，退出");
                break;
            }
        }
    }
}
