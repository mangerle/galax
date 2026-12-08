use std::sync::Arc;
use std::time::Duration;

use galax_core::Gateway;
use galax_lb::LoadBalancerRegistry;

/// 定期遍历 `LoadBalancerRegistry` 执行主动健康检查的后台循环。
///
/// 全局 tick 间隔固定为 5 秒；各服务实际检查间隔由 `ServiceLoadBalancer` 内部控制。
pub(crate) async fn run_health_check_loop(
    gateway: Arc<Gateway>,
    lb_registry: Arc<LoadBalancerRegistry>,
) {
    log::info!("健康检查后台任务已启动");
    let shutdown = gateway.shutdown_token();

    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.tick().await;
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = interval.tick() => {
                lb_registry.run_all_health_checks().await;
            }
            _ = shutdown.cancelled() => {
                log::info!("健康检查后台任务收到优雅停机信号，退出");
                break;
            }
        }
    }
}
