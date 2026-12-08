use std::sync::Arc;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;
use tokio::task::JoinSet;

use galax_common::DiscoveryConfig;
use galax_config::DynamicConfigSpec;
use galax_core::{Gateway, run_mcp_refresh_loop};
use galax_discovery::CompositeDiscoveryClient;
use galax_lb::LoadBalancerRegistry;

use crate::config_store::{init_config_store, run_config_store_loop};
use crate::dynamic_route::run_dynamic_route_loop;
use crate::health_check::run_health_check_loop;

/// 控制面聚合后台服务配置参数。
pub struct ControlPlaneConfig {
    pub dynamic_config: DynamicConfigSpec,
    pub startup_discovery: Vec<DiscoveryConfig>,
    pub dynamic_route: bool,
    pub background_threads: usize,
}

/// 统一控制面后台服务。
///
/// # 设计原理（Why）
/// 将原先分散的 4 个独立 Pingora `Service`（动态配置、路由自发现、健康检查、MCP 刷新）
/// 收敛为单一 `Service`，在共享的 Tokio Runtime 内通过 [`JoinSet`] 与全局
/// `CancellationToken` 统一编排生命周期：
/// - 消除 4 套独立 Tokio Runtime 带来的线程数成倍放大与跨 Runtime 调度开销；
/// - 在同一协程内严格串行执行「注入 `CompositeDiscoveryClient` → 初始化 `ConfigStore`
///   并应用初始配置」，彻底消除多 Service 并行启动时的竞态窗口；
/// - 停机时统一触发 `gateway.shutdown()` 并等待全部后台协程有序退出。
pub struct ControlPlaneService {
    gateway: Arc<Gateway>,
    lb_registry: Arc<LoadBalancerRegistry>,
    config: ControlPlaneConfig,
}

impl ControlPlaneService {
    pub fn new(
        gateway: Arc<Gateway>,
        lb_registry: Arc<LoadBalancerRegistry>,
        config: ControlPlaneConfig,
    ) -> Self {
        Self {
            gateway,
            lb_registry,
            config,
        }
    }
}

#[async_trait]
impl Service for ControlPlaneService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("统一控制面后台服务已启动");

        // 1. 率先注入 CompositeDiscoveryClient，确保后续 apply_dynamic 同步发现源时立即可用
        let discovery_client = Arc::new(CompositeDiscoveryClient::new(vec![]));
        self.lb_registry
            .set_discovery_client(discovery_client.clone());

        // 2. 初始化 ConfigStore、写入发现源种子并应用初始配置（失败则 fail-fast 退出）
        let store_init = init_config_store(
            &self.gateway,
            &self.config.dynamic_config,
            &self.config.startup_discovery,
        )
        .await;

        // 3. 在统一 JoinSet 中派生全部控制面后台协程
        let mut tasks = JoinSet::new();

        let gw_cfg = self.gateway.clone();
        tasks.spawn(async move {
            run_config_store_loop(gw_cfg, store_init).await;
        });

        let gw_hc = self.gateway.clone();
        let lb_hc = self.lb_registry.clone();
        tasks.spawn(async move {
            run_health_check_loop(gw_hc, lb_hc).await;
        });

        let gw_mcp = self.gateway.clone();
        tasks.spawn(async move {
            run_mcp_refresh_loop(gw_mcp).await;
        });

        if self.config.dynamic_route {
            let gw_dr = self.gateway.clone();
            tasks.spawn(async move {
                run_dynamic_route_loop(gw_dr, discovery_client).await;
            });
        } else {
            log::info!("dynamic_route 未开启，跳过兜底路由衍生协程");
        }

        // 4. 监听 Pingora 优雅停机信号，广播取消并等待全部控制面任务收敛退出
        let _ = shutdown.changed().await;
        log::info!("控制面服务收到优雅停机信号，正在通知所有后台任务退出...");
        self.gateway.shutdown();
        while let Some(res) = tasks.join_next().await {
            if let Err(e) = res {
                log::warn!("控制面后台任务退出异常: {:?}", e);
            }
        }
        log::info!("统一控制面后台服务已完全退出");
    }

    fn name(&self) -> &str {
        "ControlPlaneService"
    }

    fn threads(&self) -> Option<usize> {
        Some(self.config.background_threads)
    }
}
