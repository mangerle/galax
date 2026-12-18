use std::path::Path;
use std::sync::Arc;

use crate::Gateway;
use galax_config::GatewayConfig;
use galax_config::store::file::watcher::SingleFileWatcher;
use galax_model::TimeoutConfig;

use super::LogLevelUpdater;

/// 事件驱动监听启动配置文件（如 `gateway.yaml`），支持运行期零重启热更新
/// 全局超时基线（`timeout`）与日志过滤级别（`log.level`）。
///
/// watcher 初始化失败属于非致命降级：控制面继续提供既有配置对应的数据面能力，
/// 并在后台按指数退避重建监听器；只有收到停机信号才退出循环。
pub(super) async fn run_startup_config_watch_loop(
    runtime: Arc<Gateway>,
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
///
/// # 设计原理（Why）
/// 1. watcher 必须在读取基线内容前建立，并在建立后再次读取内容以覆盖
///    “读基线 -> 安装 inotify” 窗口内的变更，避免启动瞬间修改被永久漏掉；
/// 2. 仅在解析与全部热更新成功后才推进 `last_content`，失败时保留待重试内容并
///    指数退避重试，防止一次瞬时失败（如全局超时重建失败）永久吞掉后续相同内容事件。
async fn run_startup_config_watch_session(
    runtime: &Gateway,
    config_path: &str,
    current_timeout: &mut TimeoutConfig,
    current_log_level: &mut Option<String>,
    update_log_level: &LogLevelUpdater,
    shutdown: &tokio_util::sync::CancellationToken,
) -> StartupWatchOutcome {
    let before_watch = tokio::fs::read_to_string(config_path).await.ok();
    let watcher = match SingleFileWatcher::watch(Path::new(config_path), "启动配置文件") {
        Ok(watcher) => watcher,
        Err(error) => return StartupWatchOutcome::Retry(error),
    };
    // 覆盖安装监听前最后的窗口期：若内容已变化，立即纳入待处理内容。
    let after_watch = tokio::fs::read_to_string(config_path).await.ok();
    let mut last_applied_content = before_watch.clone();
    let mut pending_content = match (before_watch, after_watch) {
        (Some(before), Some(after)) if before != after => Some(after),
        (None, Some(after)) => Some(after),
        _ => None,
    };
    let mut retry_delay = std::time::Duration::from_secs(1);

    loop {
        let content = if let Some(content) = pending_content.take() {
            content
        } else {
            tokio::select! {
                _ = watcher.changed() => {
                    match tokio::fs::read_to_string(config_path).await {
                        Ok(content) => content,
                        Err(error) => {
                            log::warn!(
                                "启动配置文件 [{}] 读取失败，忽略本次事件: {:?}",
                                config_path,
                                error
                            );
                            continue;
                        }
                    }
                }
                _ = shutdown.cancelled() => {
                    drop(watcher);
                    log::info!("启动配置事件监听任务收到优雅停机信号，退出");
                    return StartupWatchOutcome::Shutdown;
                }
            }
        };

        if last_applied_content.as_deref() == Some(content.as_str()) {
            continue;
        }

        let content_for_parse = content.clone();
        let path_clone = config_path.to_string();
        let parsed = tokio::task::spawn_blocking(move || {
            GatewayConfig::load_from_str(&content_for_parse, &path_clone)
        })
        .await;

        let new_cfg = match parsed {
            Ok(Ok(cfg)) => cfg,
            Ok(Err(e)) => {
                log::warn!(
                    "启动配置文件 [{}] 热更新解析校验失败，保留上次已应用内容并等待文件再次变更: {:?}",
                    config_path,
                    e
                );
                continue;
            }
            Err(e) => {
                log::warn!("启动配置文件解析任务异常: {:?}", e);
                continue;
            }
        };

        let mut applied_all = true;

        if new_cfg.timeout != *current_timeout {
            match runtime.update_global_timeouts(&new_cfg.timeout).await {
                Ok(()) => {
                    *current_timeout = new_cfg.timeout.clone();
                    log::info!("已热更新全局默认超时基线（timeout）");
                }
                Err(e) => {
                    applied_all = false;
                    log::warn!("全局默认超时基线热更新失败，保留旧基线并稍后重试: {:?}", e);
                }
            }
        }

        if new_cfg.log.level != *current_log_level {
            let target_level = new_cfg.log.level.as_deref().unwrap_or("info");
            match update_log_level(target_level) {
                Ok(()) => {
                    *current_log_level = new_cfg.log.level.clone();
                    log::info!(
                        "已热更新全局日志过滤级别: level={}",
                        current_log_level.as_deref().unwrap_or("info")
                    );
                }
                Err(e) => {
                    applied_all = false;
                    log::warn!("热更新日志级别 [{}] 失败，稍后重试: {:?}", target_level, e);
                }
            }
        }

        if applied_all {
            last_applied_content = Some(content);
            retry_delay = std::time::Duration::from_secs(1);
        } else {
            // 保留待重试内容，避免相同内容因相等判断被跳过导致无重试。
            pending_content = Some(content);
            log::warn!(
                "启动配置热更新存在未成功项，{} 秒后重试 [path={}]",
                retry_delay.as_secs(),
                config_path
            );
            tokio::select! {
                _ = tokio::time::sleep(retry_delay) => {}
                _ = shutdown.cancelled() => {
                    drop(watcher);
                    log::info!("启动配置事件监听重试等待期间收到优雅停机信号，退出");
                    return StartupWatchOutcome::Shutdown;
                }
            }
            retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(30));
        }
    }
}
