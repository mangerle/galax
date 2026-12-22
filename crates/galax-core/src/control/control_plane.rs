use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::FutureExt;
use pingora::server::ShutdownWatch;
use pingora::services::Service;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::Gateway;
use galax_config::{ConfigViewHandle, DynamicConfigSpec};
use galax_discovery::DiscoveryClient;
use galax_lb::LoadBalancerRegistry;
use galax_model::{DiscoveryConfig, TimeoutConfig};

use super::config_runtime::{ConfigRuntimeInit, init_config_runtime, run_config_runtime_loop};
use super::dynamic_route::run_dynamic_route_loop;
use super::health_check::{run_health_check_loop, run_passive_refresh_loop};
use super::mcp::run_mcp_refresh_loop;
use startup_config::run_startup_config_watch_loop;

mod startup_config;

/// 启动配置热更新时调用的日志级别更新器。
pub type LogLevelUpdater = Arc<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;

/// 由外部应用注入、交由统一控制面运行时纳管的可选后台任务工厂。
///
/// # 设计原理（Why）
/// 将节点心跳等非核心后台循环通过工厂闭包注入 `ControlPlaneService`，
/// 复用控制面共享的 Tokio Runtime 与 `JoinSet`，避免为低频定时任务额外
/// 拉起独立的 Pingora `Service` 与独立线程池。
pub type ManagedBackgroundTask = Box<
    dyn FnOnce(CancellationToken) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>>
        + Send
        + Sync,
>;

/// 控制面聚合后台服务配置参数。
pub struct ControlPlaneConfig {
    pub startup_config_path: String,
    pub initial_timeout: TimeoutConfig,
    pub initial_log_level: Option<String>,
    pub dynamic_config: DynamicConfigSpec,
    pub startup_discovery: Vec<DiscoveryConfig>,
    pub dynamic_route: bool,
    /// 动态兜底路由的服务列表兜底轮询间隔。
    pub dynamic_route_poll_interval: std::time::Duration,
    pub background_threads: usize,
    pub update_log_level: LogLevelUpdater,
    /// 可选节点心跳上报任务（并入统一控制面 JoinSet，标记为 `Degraded`）。
    pub node_heartbeat_task: Option<ManagedBackgroundTask>,
    /// 可选 OTLP 链路追踪批量上报任务（并入统一控制面 JoinSet，标记为 `Degraded`）。
    pub tracing_export_task: Option<ManagedBackgroundTask>,
    /// 可选 Redis 分布式后端生命周期与集群拓扑刷新任务（当 `redis_fail_fast == true` 时视为 `Critical`）。
    pub redis_maintenance_task: Option<ManagedBackgroundTask>,
    /// 当 `redis.pool.fail_fast == true` 时，Redis 首次连接失败将触发控制面关键故障并拒绝就绪。
    pub redis_fail_fast: bool,
}

/// 统一控制面后台服务。
///
/// # 设计原理（Why）
/// 将原先分散的 4 个独立 Pingora `Service`（动态配置、路由自发现、健康检查、MCP 刷新）
/// 收敛为单一 `Service`，在共享的 Tokio Runtime 内通过 [`JoinSet`] 与全局
/// `CancellationToken` 统一编排生命周期：
/// - 消除 4 套独立 Tokio Runtime 带来的线程数成倍放大与跨 Runtime 调度开销；
/// - 在同一协程内严格串行执行「注入 `CompositeDiscoveryClient` → 初始化配置仓库
///   并应用初始配置」，彻底消除多 Service 并行启动时的竞态窗口；
/// - 停机时统一触发 `gateway.shutdown()` 并等待全部后台协程有序退出。
pub struct ControlPlaneService {
    runtime: Arc<Gateway>,
    lb_registry: Arc<LoadBalancerRegistry>,
    config_view_handle: ConfigViewHandle,
    config: ControlPlaneConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlTask {
    ConfigRuntime,
    HealthCheck,
    PassiveRefresh,
    McpRefresh,
    DynamicRoute,
    StartupConfig,
    NodeHeartbeat,
    TracingExport,
    RedisMaintenance,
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
        runtime: Arc<Gateway>,
        lb_registry: Arc<LoadBalancerRegistry>,
        config_view_handle: ConfigViewHandle,
        config: ControlPlaneConfig,
    ) -> Self {
        Self {
            runtime,
            lb_registry,
            config_view_handle,
            config,
        }
    }

    /// 初始化配置仓库并应用首份权威配置。
    async fn initialize_runtime(&self, shutdown: &mut ShutdownWatch) -> Option<ConfigRuntimeInit> {
        let runtime_shutdown = self.runtime.shutdown_token();
        let initialized = tokio::select! {
            result = init_config_runtime(
                self.runtime.as_ref(),
                &self.config_view_handle,
                &self.config.dynamic_config,
                &self.config.startup_discovery,
                &runtime_shutdown,
            ) => result,
            _ = shutdown.changed() => {
                log::info!("控制面在配置初始化期间收到停机信号，取消启动");
                self.runtime.shutdown();
                return None;
            }
        };
        match initialized {
            Ok(init) => Some(init),
            Err(error) => {
                log::error!("控制面启动失败，网关保持未就绪并停止后台任务: {:?}", error);
                self.runtime.fail();
                None
            }
        }
    }

    /// 在统一 JoinSet 中派生全部控制面后台协程（Redis 任务已在 `start_service` 优先启动）。
    fn spawn_control_tasks(
        &mut self,
        mut tasks: JoinSet<TaskCompletion>,
        store_init: ConfigRuntimeInit,
    ) -> JoinSet<TaskCompletion> {
        tasks.spawn(run_managed_task(
            ControlTask::ConfigRuntime,
            TaskKind::Critical,
            run_config_runtime_loop(self.runtime.clone(), store_init),
        ));
        tasks.spawn(run_managed_task(
            ControlTask::HealthCheck,
            TaskKind::Critical,
            run_health_check_loop(self.runtime.clone(), self.lb_registry.clone()),
        ));
        tasks.spawn(run_managed_task(
            ControlTask::PassiveRefresh,
            TaskKind::Degraded,
            run_passive_refresh_loop(self.runtime.clone(), self.lb_registry.clone()),
        ));
        tasks.spawn(run_managed_task(
            ControlTask::McpRefresh,
            TaskKind::Degraded,
            run_mcp_refresh_loop(self.runtime.clone()),
        ));
        if self.config.dynamic_route {
            tasks.spawn(run_managed_task(
                ControlTask::DynamicRoute,
                TaskKind::Critical,
                run_dynamic_route_loop(
                    self.runtime.clone(),
                    self.runtime.discovery_client(),
                    self.config.dynamic_route_poll_interval,
                ),
            ));
        } else {
            log::info!("dynamic_route 未开启，跳过兜底路由衍生协程");
        }
        tasks.spawn(run_managed_task(
            ControlTask::StartupConfig,
            TaskKind::Degraded,
            run_startup_config_watch_loop(
                self.runtime.clone(),
                self.config.startup_config_path.clone(),
                self.config.initial_timeout.clone(),
                self.config.initial_log_level.clone(),
                self.config.update_log_level.clone(),
            ),
        ));
        if let Some(heartbeat_factory) = self.config.node_heartbeat_task.take() {
            let shutdown_token = self.runtime.shutdown_token();
            tasks.spawn(run_managed_task(
                ControlTask::NodeHeartbeat,
                TaskKind::Degraded,
                heartbeat_factory(shutdown_token),
            ));
        }
        if let Some(tracing_factory) = self.config.tracing_export_task.take() {
            let shutdown_token = self.runtime.shutdown_token();
            tasks.spawn(run_managed_task(
                ControlTask::TracingExport,
                TaskKind::Degraded,
                tracing_factory(shutdown_token),
            ));
        }
        tasks
    }

    fn spawn_redis_task(&mut self, tasks: &mut JoinSet<TaskCompletion>) {
        if let Some(redis_factory) = self.config.redis_maintenance_task.take() {
            let shutdown_token = self.runtime.shutdown_token();
            let kind = if self.config.redis_fail_fast {
                TaskKind::Critical
            } else {
                TaskKind::Degraded
            };
            tasks.spawn(run_managed_task(
                ControlTask::RedisMaintenance,
                kind,
                redis_factory(shutdown_token),
            ));
        }
    }

    /// 监控任务退出；返回 `true` 表示发生不可恢复的控制面故障。
    async fn monitor_control_tasks(
        &self,
        tasks: &mut JoinSet<TaskCompletion>,
        shutdown: &mut ShutdownWatch,
    ) -> bool {
        loop {
            tokio::select! {
                _ = shutdown.changed() => return false,
                result = tasks.join_next() => {
                    if matches!(classify_task_exit(result), TaskMonitorDecision::Fail) {
                        return true;
                    }
                }
            }
        }
    }

    /// 在 10 秒窗口内等待所有后台任务退出，超时后强制中止。
    async fn drain_control_tasks(&self, tasks: &mut JoinSet<TaskCompletion>) {
        let drained = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(result) = tasks.join_next().await {
                log_task_exit(result);
            }
        })
        .await;
        if drained.is_err() {
            log::warn!("控制面后台任务优雅停机超时（10s），强制中止剩余任务");
            tasks.abort_all();
        }
    }

    /// 销毁服务发现客户端，失败只记录告警，不阻塞进程退出。
    async fn dispose_discovery(&self) {
        if let Err(error) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.runtime.discovery_client().dispose(),
        )
        .await
        {
            log::warn!("服务发现客户端停机销毁超时或失败: {:?}", error);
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
        let mut tasks = JoinSet::new();
        // 先启动 Redis 维护任务，确保 fail_fast=true 时在首份配置初始化期间也能并行尽早触发故障门禁。
        self.spawn_redis_task(&mut tasks);
        let init_result = if self.config.redis_fail_fast {
            tokio::select! {
                init = self.initialize_runtime(&mut shutdown) => init,
                exited = tasks.join_next() => {
                    if matches!(classify_task_exit(exited), TaskMonitorDecision::Fail) {
                        log::error!("Redis 首次连接失败（fail_fast=true），中止控制面启动");
                        self.runtime.fail();
                        self.drain_control_tasks(&mut tasks).await;
                        return;
                    }
                    self.initialize_runtime(&mut shutdown).await
                }
            }
        } else {
            self.initialize_runtime(&mut shutdown).await
        };
        let Some(store_init) = init_result else {
            self.drain_control_tasks(&mut tasks).await;
            return;
        };
        let mut tasks = self.spawn_control_tasks(tasks, store_init);
        let runtime_failure = self.monitor_control_tasks(&mut tasks, &mut shutdown).await;

        if runtime_failure {
            log::error!("控制面运行期故障，正在取消数据面并收口所有后台任务");
            self.runtime.fail();
        } else {
            log::info!("控制面服务收到优雅停机信号，正在通知所有后台任务退出...");
            self.runtime.shutdown();
        }
        self.drain_control_tasks(&mut tasks).await;
        self.dispose_discovery().await;
        log::info!("统一控制面后台服务已完全退出");
    }

    fn name(&self) -> &str {
        "ControlPlaneService"
    }

    fn threads(&self) -> Option<usize> {
        Some(self.config.background_threads)
    }
}

/// 单个后台任务退出后的控制面决策。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskMonitorDecision {
    Continue,
    Fail,
}

/// 区分可选任务降级与关键任务故障。
fn classify_task_exit(
    result: Option<Result<TaskCompletion, tokio::task::JoinError>>,
) -> TaskMonitorDecision {
    match result {
        Some(Ok(completion)) if completion.kind == TaskKind::Critical => {
            if completion.panicked {
                log::error!(
                    "控制面关键后台任务 [{:?}] 发生 panic，触发全局故障",
                    completion.task
                );
            } else {
                log::error!(
                    "控制面关键后台任务 [{:?}] 在未收到停机信号前意外退出",
                    completion.task
                );
            }
            TaskMonitorDecision::Fail
        }
        Some(Ok(completion)) => {
            if completion.panicked {
                log::error!(
                    "控制面可选后台任务 [{:?}] 发生 panic，进入降级运行",
                    completion.task
                );
            } else {
                log::warn!(
                    "控制面可选后台任务 [{:?}] 提前退出，进入降级运行",
                    completion.task
                );
            }
            TaskMonitorDecision::Continue
        }
        Some(Err(error)) if error.is_panic() => {
            log::error!("控制面后台任务发生未捕获 panic: {:?}", error);
            TaskMonitorDecision::Fail
        }
        Some(Err(error)) => {
            log::error!("控制面后台任务异常中止: {:?}", error);
            TaskMonitorDecision::Fail
        }
        None => {
            log::error!("所有控制面后台任务均已提前退出");
            TaskMonitorDecision::Fail
        }
    }
}

/// 停机收口阶段记录单个任务退出结果。
fn log_task_exit(result: Result<TaskCompletion, tokio::task::JoinError>) {
    match result {
        Ok(completion) if completion.panicked => {
            log::warn!(
                "控制面后台任务 [{:?}] 退出时仍带有 panic 标记",
                completion.task
            );
        }
        Ok(_) => {}
        Err(error) => log::warn!("控制面后台任务退出异常: {:?}", error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::Notify;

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

    #[test]
    fn critical_task_exit_triggers_control_plane_failure() {
        let completion = TaskCompletion {
            task: ControlTask::ConfigRuntime,
            kind: TaskKind::Critical,
            panicked: false,
        };
        assert_eq!(
            classify_task_exit(Some(Ok(completion))),
            TaskMonitorDecision::Fail
        );
    }

    #[test]
    fn degraded_task_exit_keeps_control_plane_running() {
        let completion = TaskCompletion {
            task: ControlTask::McpRefresh,
            kind: TaskKind::Degraded,
            panicked: true,
        };
        assert_eq!(
            classify_task_exit(Some(Ok(completion))),
            TaskMonitorDecision::Continue
        );
    }
}
