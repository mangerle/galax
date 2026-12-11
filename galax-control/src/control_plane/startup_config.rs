use std::sync::Arc;

use tokio::sync::Notify;

use galax_config::GatewayConfig;
use galax_model::TimeoutConfig;
use galax_runtime_api::ControlPlaneRuntime;

use super::LogLevelUpdater;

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
pub(super) async fn run_startup_config_watch_loop(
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
pub(super) enum StartupWatchOutcome {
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
