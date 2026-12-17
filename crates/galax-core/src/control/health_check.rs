use std::sync::Arc;
use std::time::Duration;

use crate::Gateway;
use galax_lb::LoadBalancerRegistry;

/// 定期遍历 `LoadBalancerRegistry` 执行主动健康检查的后台循环。
///
/// 全局 tick 间隔为 1 秒；各服务实际检查间隔由 `ServiceLoadBalancer` 内部按秒精准门控，
/// 未到间隔的服务毫秒级跳过，避免 5s 粗粒度对齐导致的探测延迟。
pub(crate) async fn run_health_check_loop(
    runtime: Arc<Gateway>,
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

/// 定期消费被动健康脏标记并异步重编健康快照的后台循环。
///
/// 与主动健康检查循环独立运行，全局 tick 间隔为 1 秒：保留固定的刷新周期上界，
/// 同时避免慢主动探测占满健康检查并发队列后拖延被动摘除/恢复生效。
pub(crate) async fn run_passive_refresh_loop(
    runtime: Arc<Gateway>,
    lb_registry: Arc<LoadBalancerRegistry>,
) {
    log::info!("被动健康快照刷新后台任务已启动");
    let shutdown = runtime.shutdown_token();

    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.tick().await;
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = interval.tick() => {
                tokio::select! {
                    _ = lb_registry.flush_all_passive_refreshes() => {}
                    _ = shutdown.cancelled() => {
                        log::info!("被动健康快照刷新后台任务在刷新期间收到优雅停机信号，退出");
                        break;
                    }
                }
            }
            _ = shutdown.cancelled() => {
                log::info!("被动健康快照刷新后台任务收到优雅停机信号，退出");
                break;
            }
        }
    }
}
