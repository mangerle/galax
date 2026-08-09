use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;

use galax_lb::LoadBalancerRegistry;

/// 健康检查后台服务。
///
/// 定期遍历 `LoadBalancerRegistry` 中所有已懒加载的服务,
/// 对每个服务中配置了健康检查的实例执行探测。
/// 全局 tick 间隔固定为 5 秒；各服务的实际检查间隔由 ServiceLoadBalancer
pub struct HealthCheckService {
    lb_registry: Arc<LoadBalancerRegistry>,
    /// 本服务使用的 tokio worker 数(来自 gateway.yaml 的 background_threads)
    background_threads: usize,
}

impl HealthCheckService {
    pub fn new(lb_registry: Arc<LoadBalancerRegistry>, background_threads: usize) -> Self {
        Self {
            lb_registry,
            background_threads,
        }
    }
}

#[async_trait]
impl Service for HealthCheckService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("健康检查后台服务已启动");

        let mut interval = tokio::time::interval(Duration::from_secs(5));
        // 跳过首次瞬间 tick, 给其他服务时间完成初始化
        interval.tick().await;
        // 轮次耗时超过 5s 时,默认 MissedTickBehavior::Burst 会让下次 tick 立即
        // 返回(补偿被跳过的 tick):若每轮都超时,循环退化为背靠背连续执行、
        // 无任何休眠——CPU 持续满载(每轮 spawn/join 全部服务任务)且探测紧贴
        // 背靠背打向上游。Skip 跳过错过的 tick,保持 5s 节拍。
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    self.lb_registry.run_all_health_checks().await;
                }
                _ = shutdown.changed() => {
                    log::info!("健康检查服务收到优雅停机信号, 退出");
                    break;
                }
            }
        }
    }

    fn name(&self) -> &str {
        "HealthCheckService"
    }

    /// 控制面服务线程数取自 gateway.yaml 的 `background_threads`:覆盖全局
    /// pingora.threads(4),否则每个服务都占 4 线程,线程数被服务数成倍放大。
    fn threads(&self) -> Option<usize> {
        Some(self.background_threads)
    }
}
