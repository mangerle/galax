use std::sync::Arc;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;
use tokio::task::JoinSet;

use galax_common::{DiscoveryConfig, TimeoutConfig};
use galax_config::{DynamicConfigSpec, GatewayConfig};
use galax_core::{Gateway, run_mcp_refresh_loop};
use galax_discovery::DiscoveryClient;
use galax_lb::LoadBalancerRegistry;

use crate::config_store::{init_config_store, run_config_store_loop};
use crate::dynamic_route::run_dynamic_route_loop;
use crate::health_check::run_health_check_loop;

/// 控制面聚合后台服务配置参数。
pub struct ControlPlaneConfig {
    pub startup_config_path: String,
    pub initial_timeout: TimeoutConfig,
    pub initial_log_level: Option<String>,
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

        // 1. 初始化 ConfigStore、写入发现源种子并应用初始配置（失败则 fail-fast 退出）
        let store_init = init_config_store(
            &self.gateway,
            &self.config.dynamic_config,
            &self.config.startup_discovery,
        )
        .await;

        // 2. 在统一 JoinSet 中派生全部控制面后台协程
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
            let discovery_client = self.gateway.control.discovery.clone();
            tasks.spawn(async move {
                run_dynamic_route_loop(gw_dr, discovery_client).await;
            });
        } else {
            log::info!("dynamic_route 未开启，跳过兜底路由衍生协程");
        }

        let gw_sc = self.gateway.clone();
        let sc_path = self.config.startup_config_path.clone();
        let init_timeout = self.config.initial_timeout.clone();
        let init_log_level = self.config.initial_log_level.clone();
        tasks.spawn(async move {
            run_startup_config_watch_loop(gw_sc, sc_path, init_timeout, init_log_level).await;
        });

        // 3. 运行期同步监控后台协程退出/panic，收到优雅停机信号后带超时收口
        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    break;
                }
                res = tasks.join_next() => {
                    match res {
                        Some(Ok(())) => {
                            log::error!("控制面后台任务在未收到停机信号前意外退出");
                        }
                        Some(Err(e)) if e.is_panic() => {
                            log::error!("控制面关键后台任务发生 panic: {:?}", e);
                        }
                        Some(Err(e)) => {
                            log::error!("控制面后台任务异常中止: {:?}", e);
                        }
                        None => {
                            log::error!("所有控制面后台任务均已提前退出");
                            break;
                        }
                    }
                }
            }
        }

        log::info!("控制面服务收到优雅停机信号，正在通知所有后台任务退出...");
        self.gateway.shutdown();
        let drain_result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(res) = tasks.join_next().await {
                if let Err(e) = res {
                    log::warn!("控制面后台任务退出异常: {:?}", e);
                }
            }
        })
        .await;
        if drain_result.is_err() {
            log::warn!("控制面后台任务优雅停机超时（10s），强制中止剩余任务");
            tasks.abort_all();
        }
        if let Err(e) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.gateway.control.discovery.dispose(),
        )
        .await
        {
            log::warn!("服务发现客户端停机销毁超时或失败: {:?}", e);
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

/// 判断文件防抖事件是否触及启动配置文件（含原子保存的 `.tmp` 临时文件）。
fn touches_startup_config(
    events: &[notify_debouncer_mini::DebouncedEvent],
    target_path: &std::path::Path,
) -> bool {
    if events.is_empty() {
        return true;
    }
    let Some(target_name) = target_path.file_name() else {
        return true;
    };
    let tmp_name = format!(".{}.tmp", target_name.to_string_lossy());
    events.iter().any(|ev| {
        ev.path
            .file_name()
            .is_some_and(|name| name == target_name || name.to_string_lossy() == tmp_name)
    })
}

/// 事件驱动监听启动配置文件（如 `gateway.yaml`），支持运行期零重启热更新
/// 全局超时基线（`timeout`）与日志过滤级别（`log.level`）。
async fn run_startup_config_watch_loop(
    gateway: Arc<Gateway>,
    config_path: String,
    mut current_timeout: TimeoutConfig,
    mut current_log_level: Option<String>,
) {
    let shutdown = gateway.shutdown_token();
    let target_path = std::path::PathBuf::from(&config_path);
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));

    // 有界通道桥接 notify 同步回调与异步控制面循环，避免高频率事件导致积压
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(8);
    let target_for_cb = target_path.clone();
    let debouncer_res = notify_debouncer_mini::new_debouncer(
        std::time::Duration::from_millis(300),
        move |res: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            if let Ok(events) = res
                && touches_startup_config(&events, &target_for_cb)
            {
                let _ = tx.try_send(());
            }
        },
    );

    let mut debouncer = match debouncer_res {
        Ok(d) => d,
        Err(e) => {
            log::warn!(
                "初始化启动配置事件监听器失败，将跳过启动配置热更新: {:?}",
                e
            );
            return;
        }
    };

    if let Err(e) = debouncer
        .watcher()
        .watch(&parent, notify::RecursiveMode::NonRecursive)
    {
        log::warn!(
            "监听启动配置目录 [{}] 失败，将跳过启动配置热更新: {:?}",
            parent.display(),
            e
        );
        return;
    }

    let mut last_content = tokio::fs::read_to_string(&config_path).await.ok();

    loop {
        tokio::select! {
            Some(()) = rx.recv() => {
                let Ok(content) = tokio::fs::read_to_string(&config_path).await else {
                    continue;
                };
                if last_content.as_deref() == Some(content.as_str()) {
                    continue;
                }
                last_content = Some(content);

                let path_clone = config_path.clone();
                let parsed = tokio::task::spawn_blocking(move || {
                    GatewayConfig::load_from_path(&path_clone)
                })
                .await;

                let new_cfg = match parsed {
                    Ok(Ok(cfg)) => cfg,
                    Ok(Err(e)) => {
                        log::warn!("启动配置文件 [{}] 热更新解析校验失败，已忽略本次变更: {:?}", config_path, e);
                        continue;
                    }
                    Err(e) => {
                        log::warn!("启动配置文件解析任务异常: {:?}", e);
                        continue;
                    }
                };

                if new_cfg.timeout != current_timeout {
                    match gateway.update_global_timeouts(&new_cfg.timeout).await {
                        Ok(()) => {
                            current_timeout = new_cfg.timeout;
                            log::info!("已热更新全局默认超时基线（timeout）");
                        }
                        Err(e) => {
                            log::warn!(
                                "全局默认超时基线热更新失败，保留旧基线并等待下次配置事件重试: {:?}",
                                e
                            );
                        }
                    }
                }

                if new_cfg.log.level != current_log_level {
                    let target_level = new_cfg.log.level.as_deref().unwrap_or("info");
                    match crate::logging::update_log_level(target_level) {
                        Ok(()) => {
                            current_log_level = new_cfg.log.level;
                            log::info!(
                                "已热更新全局日志过滤级别: level={}",
                                current_log_level.as_deref().unwrap_or("info")
                            );
                        }
                        Err(e) => {
                            log::warn!("热更新日志级别 [{}] 失败: {:?}", target_level, e);
                        }
                    }
                }
            }
            _ = shutdown.cancelled() => {
                drop(debouncer);
                log::info!("启动配置事件监听任务收到优雅停机信号，退出");
                break;
            }
        }
    }
}
