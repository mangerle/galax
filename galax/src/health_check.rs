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
}

impl HealthCheckService {
    pub fn new(lb_registry: Arc<LoadBalancerRegistry>) -> Self {
        Self { lb_registry }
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
}
