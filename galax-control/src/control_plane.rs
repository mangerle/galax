use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use pingora::server::ShutdownWatch;
use pingora::services::Service;
use tokio::sync::Notify;
use tokio::task::JoinSet;

use galax_config::{ConfigStoreHandle, DynamicConfigSpec, GatewayConfig};
use galax_discovery::DiscoveryClient;
use galax_lb::LoadBalancerRegistry;
use galax_model::{DiscoveryConfig, TimeoutConfig};
use galax_runtime_api::ControlPlaneRuntime;

use crate::config_store::{init_config_store, run_config_store_loop};
use crate::dynamic_route::run_dynamic_route_loop;
use crate::health_check::run_health_check_loop;
use crate::mcp::run_mcp_refresh_loop;

/// 启动配置热更新时调用的日志级别更新器。
pub type LogLevelUpdater = Arc<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;

/// 控制面聚合后台服务配置参数。
pub struct ControlPlaneConfig {
    pub startup_config_path: String,
    pub initial_timeout: TimeoutConfig,
    pub initial_log_level: Option<String>,
    pub dynamic_config: DynamicConfigSpec,
    pub startup_discovery: Vec<DiscoveryConfig>,
    pub dynamic_route: bool,
    pub background_threads: usize,
    pub update_log_level: LogLevelUpdater,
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
    runtime: Arc<dyn ControlPlaneRuntime>,
    lb_registry: Arc<LoadBalancerRegistry>,
    config_store_handle: ConfigStoreHandle,
    config: ControlPlaneConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlTask {
    ConfigStore,
    HealthCheck,
    McpRefresh,
    DynamicRoute,
    StartupConfig,
}

/// 控制面任务的重要性。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    /// 主链路任务退出会使配置或路由状态失去维护能力。
    Critical,
    /// 可选增强任务退出只降低热更新能力，不应直接拖垮数据面。
    Degraded,
}

/// 控制面任务退出结果。
struct TaskCompletion {
    task: ControlTask,
    kind: TaskKind,
    panicked: bool,
}

/// 在任务边界捕获 panic，保证可选任务 panic 也能被控制面识别并降级处理。
async fn run_managed_task<F>(task: ControlTask, kind: TaskKind, future: F) -> TaskCompletion
where
    F: Future<Output = ()> + Send + 'static,
{
    let panicked = AssertUnwindSafe(future).catch_unwind().await.is_err();
    TaskCompletion {
        task,
        kind,
        panicked,
    }
}

impl ControlPlaneService {
    pub fn new(
        runtime: Arc<dyn ControlPlaneRuntime>,
        lb_registry: Arc<LoadBalancerRegistry>,
        config_store_handle: ConfigStoreHandle,
        config: ControlPlaneConfig,
    ) -> Self {
        Self {
            runtime,
            lb_registry,
            config_store_handle,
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

        if !self.config.startup_discovery.is_empty() {
            log::warn!(
                "gateway.yaml 的 discovery 字段已废弃，将仅在动态配置 discovery_sources 为空时写入一次迁移种子；请尽快迁移到动态配置"
            );
        }

        // 1. 初始化 ConfigStore、发布共享句柄、写入发现源种子并应用初始配置。
        // 启动失败不再直接 process::exit，而是通过网关取消令牌进入数据面 503 降级并记录完整错误。
        let gateway_shutdown = self.runtime.shutdown_token();
        let store_init = tokio::select! {
            result = init_config_store(
                self.runtime.as_ref(),
                &self.config_store_handle,
                &self.config.dynamic_config,
                &self.config.startup_discovery,
                &gateway_shutdown,
            ) => result,
            _ = shutdown.changed() => {
                log::info!("控制面在配置初始化期间收到停机信号，取消启动");
                self.runtime.shutdown();
                return;
            }
        };
        let store_init = match store_init {
            Ok(init) => init,
            Err(e) => {
                log::error!("控制面启动失败，网关保持未就绪并停止后台任务: {:?}", e);
                self.runtime.fail();
                return;
            }
        };

        // 2. 在统一 JoinSet 中派生全部控制面后台协程
        let mut tasks = JoinSet::new();

        let gw_cfg = self.runtime.clone();
        tasks.spawn(run_managed_task(
            ControlTask::ConfigStore,
            TaskKind::Critical,
            run_config_store_loop(gw_cfg, store_init),
        ));

        let gw_hc = self.runtime.clone();
        let lb_hc = self.lb_registry.clone();
        tasks.spawn(run_managed_task(
            ControlTask::HealthCheck,
            TaskKind::Critical,
            run_health_check_loop(gw_hc, lb_hc),
        ));

        let gw_mcp = self.runtime.clone();
        tasks.spawn(run_managed_task(
            ControlTask::McpRefresh,
            TaskKind::Degraded,
            run_mcp_refresh_loop(gw_mcp),
        ));

        if self.config.dynamic_route {
            let gw_dr = self.runtime.clone();
            let discovery_client = self.runtime.discovery_client();
            tasks.spawn(run_managed_task(
                ControlTask::DynamicRoute,
                TaskKind::Critical,
                run_dynamic_route_loop(gw_dr, discovery_client),
            ));
        } else {
            log::info!("dynamic_route 未开启，跳过兜底路由衍生协程");
        }

        let gw_sc = self.runtime.clone();
        let sc_path = self.config.startup_config_path.clone();
        let init_timeout = self.config.initial_timeout.clone();
        let init_log_level = self.config.initial_log_level.clone();
        let update_log_level = self.config.update_log_level.clone();
        tasks.spawn(run_managed_task(
            ControlTask::StartupConfig,
            TaskKind::Degraded,
            run_startup_config_watch_loop(
                gw_sc,
                sc_path,
                init_timeout,
                init_log_level,
                update_log_level,
            ),
        ));

        // 3. 运行期持续监控任务退出/panic；关键任务退出触发故障，非关键任务只降级。
        let runtime_failure = loop {
            tokio::select! {
                _ = shutdown.changed() => break false,
                res = tasks.join_next() => {
                    match res {
                        Some(Ok(completion)) if completion.kind == TaskKind::Critical => {
                            if completion.panicked {
                                log::error!("控制面关键后台任务 [{:?}] 发生 panic，触发全局故障", completion.task);
                            } else {
                                log::error!("控制面关键后台任务 [{:?}] 在未收到停机信号前意外退出", completion.task);
                            }
                            break true;
                        }
                        Some(Ok(completion)) => {
                            if completion.panicked {
                                log::error!("控制面可选后台任务 [{:?}] 发生 panic，进入降级运行", completion.task);
                            } else {
                                log::warn!("控制面可选后台任务 [{:?}] 提前退出，进入降级运行", completion.task);
                            }
                        }
                        Some(Err(e)) if e.is_panic() => {
                            log::error!("控制面后台任务发生未捕获 panic: {:?}", e);
                            break true;
                        }
                        Some(Err(e)) => {
                            log::error!("控制面后台任务异常中止: {:?}", e);
                            break true;
                        }
                        None => {
                            log::error!("所有控制面后台任务均已提前退出");
                            break true;
                        }
                    }
                }
            }
        };

        if runtime_failure {
            log::error!("控制面运行期故障，正在取消数据面并收口所有后台任务");
            self.runtime.fail();
        } else {
            log::info!("控制面服务收到优雅停机信号，正在通知所有后台任务退出...");
            self.runtime.shutdown();
        }
        let drain_result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(res) = tasks.join_next().await {
                match res {
                    Ok(completion) if completion.panicked => {
                        log::warn!(
                            "控制面后台任务 [{:?}] 退出时仍带有 panic 标记",
                            completion.task
                        );
                    }
                    Ok(_) => {}
                    Err(e) => log::warn!("控制面后台任务退出异常: {:?}", e),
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
            self.runtime.discovery_client().dispose(),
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
///
/// watcher 初始化失败属于非致命降级：控制面继续提供既有配置对应的数据面能力，
/// 并在后台按指数退避重建监听器；只有收到停机信号才退出循环。
async fn run_startup_config_watch_loop(
    runtime: Arc<dyn ControlPlaneRuntime>,
    config_path: String,
    mut current_timeout: TimeoutConfig,
    mut current_log_level: Option<String>,
    update_log_level: LogLevelUpdater,
) {
    let shutdown = runtime.shutdown_token();
    let mut retry_delay = std::time::Duration::from_secs(1);

    loop {
        match run_startup_config_watch_session(
            runtime.as_ref(),
            &config_path,
            &mut current_timeout,
            &mut current_log_level,
            &update_log_level,
            &shutdown,
        )
        .await
        {
            StartupWatchOutcome::Shutdown => break,
            StartupWatchOutcome::Retry(error) => {
                log::warn!(
                    "启动配置事件监听器不可用，{} 秒后重试（当前数据面继续使用已加载配置）: {:?}",
                    retry_delay.as_secs(),
                    error
                );
                tokio::select! {
                    _ = tokio::time::sleep(retry_delay) => {}
                    _ = shutdown.cancelled() => {
                        log::info!("启动配置监听重试等待期间收到优雅停机信号，退出");
                        break;
                    }
                }
                retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(30));
            }
        }
    }
}

/// 单次启动配置监听会话结果。
enum StartupWatchOutcome {
    /// 收到停机信号，监听循环正常退出。
    Shutdown,
    /// watcher 无法建立或注册监听，需要退避后重建。
    Retry(anyhow::Error),
}

/// 建立一次启动配置 watcher 并运行到停机信号。
async fn run_startup_config_watch_session(
    runtime: &dyn ControlPlaneRuntime,
    config_path: &str,
    current_timeout: &mut TimeoutConfig,
    current_log_level: &mut Option<String>,
    update_log_level: &LogLevelUpdater,
    shutdown: &tokio_util::sync::CancellationToken,
) -> StartupWatchOutcome {
    let target_path = std::path::PathBuf::from(config_path);
    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));

    // 防抖后的监听事件是“配置可能需要重读”的合并信号，不承载逐条事件。
    // Notify 会保存一次唤醒许可：即使回调先于异步循环等待也会在下一轮被消费，
    // 不会像有界通道 try_send 失败那样永久丢失本次变更。
    let change_notify = Arc::new(Notify::new());
    let notify_for_cb = change_notify.clone();
    let target_for_cb = target_path.clone();
    let mut debouncer = match notify_debouncer_mini::new_debouncer(
        std::time::Duration::from_millis(300),
        move |res: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
            if let Ok(events) = res
                && touches_startup_config(&events, &target_for_cb)
            {
                notify_for_cb.notify_one();
            }
        },
    ) {
        Ok(debouncer) => debouncer,
        Err(error) => return StartupWatchOutcome::Retry(anyhow::Error::new(error)),
    };

    if let Err(error) = debouncer
        .watcher()
        .watch(&parent, notify::RecursiveMode::NonRecursive)
    {
        return StartupWatchOutcome::Retry(anyhow::Error::new(error));
    }

    let mut last_content = tokio::fs::read_to_string(config_path).await.ok();

    loop {
        tokio::select! {
            _ = change_notify.notified() => {
                let Ok(content) = tokio::fs::read_to_string(config_path).await else {
                    continue;
                };
                if last_content.as_deref() == Some(content.as_str()) {
                    continue;
                }
                last_content = Some(content);

                let path_clone = config_path.to_string();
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

                if new_cfg.timeout != *current_timeout {
                    match runtime.update_global_timeouts(&new_cfg.timeout).await {
                        Ok(()) => {
                            *current_timeout = new_cfg.timeout;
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

                if new_cfg.log.level != *current_log_level {
                    let target_level = new_cfg.log.level.as_deref().unwrap_or("info");
                    match update_log_level(target_level) {
                        Ok(()) => {
                            *current_log_level = new_cfg.log.level;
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
                return StartupWatchOutcome::Shutdown;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn managed_degraded_task_captures_panic_for_degraded_handling() {
        let completion = run_managed_task(ControlTask::StartupConfig, TaskKind::Degraded, async {
            panic!("测试用可选任务 panic")
        })
        .await;

        assert_eq!(completion.task, ControlTask::StartupConfig);
        assert_eq!(completion.kind, TaskKind::Degraded);
        assert!(completion.panicked);
    }

    #[tokio::test]
    async fn startup_config_notify_retains_early_wakeup() {
        let notify = Notify::new();
        notify.notify_one();

        tokio::time::timeout(std::time::Duration::from_millis(100), notify.notified())
            .await
            .expect("提前发送的配置变更通知不得丢失");
    }
}
