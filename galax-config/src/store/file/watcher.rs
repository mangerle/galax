use crate::dynamic::DynamicConfig;
use crate::store::file::store::FileConfigStore;
use anyhow::{Context, Result};
use galax_common::store::{ConfigEvent, ConfigNotification, diff_configs};
use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// 计算用于挂载 inotify 监听的有效父目录。
pub(crate) fn effective_parent(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 启动文件监听线程(构造时调用一次)，返回初始配置缓存与线程停止句柄。
pub(crate) fn spawn_watcher(
    path: PathBuf,
    event_tx: broadcast::Sender<ConfigNotification>,
    initial_cache: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
    shutdown_token: CancellationToken,
) -> Result<(Option<DynamicConfig>, std::thread::JoinHandle<()>)> {
    let parent = effective_parent(&path);

    let (raw_tx, raw_rx) = std::sync::mpsc::channel();
    let mut debouncer = new_debouncer(Duration::from_millis(300), raw_tx)
        .map_err(|e| anyhow::anyhow!("构造文件监听 debouncer 失败: {:?}", e))?;
    debouncer
        .watcher()
        .watch(&parent, RecursiveMode::NonRecursive)
        .map_err(|e| anyhow::anyhow!("监听单文件父目录 {:?} 失败: {:?}", parent, e))?;

    let initial_content = FileConfigStore::read_content(&path).ok();
    let (initial_prev, prev_reliable) = match initial_content.as_deref() {
        Some(content) => match FileConfigStore::parse_content(content, &path) {
            Ok(c) => (c, true),
            Err(_) => (DynamicConfig::default(), false),
        },
        None => (DynamicConfig::default(), false),
    };

    let cache_to_return = if prev_reliable {
        Some(initial_prev.clone())
    } else {
        None
    };

    log::info!(
        "动态配置文件监听器已启动 [path={:?}, parent={:?}]",
        path,
        parent
    );

    let handle = std::thread::Builder::new()
        .name("galax-cfg-watcher".into())
        .spawn(move || {
            let _debouncer = debouncer;

            let mut prev: DynamicConfig = initial_prev;
            let mut prev_reliable = prev_reliable;
            let mut last_content: Option<String> = initial_content;

            loop {
                if shutdown_token.is_cancelled() {
                    break;
                }
                let res = match raw_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(res) => res,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                if shutdown_token.is_cancelled() {
                    break;
                }
                let events = res.unwrap_or_else(|errs| {
                    log::error!(
                        "动态配置文件监听事件异常(疑似 inotify 队列溢出,强制重扫): {:?}",
                        errs
                    );
                    Vec::new()
                });

                log::debug!(
                    "检测到父目录 [parent={:?}] 发生变更，尝试重新扫描 (event paths: {:?})",
                    parent,
                    events.iter().map(|e| &e.path).collect::<Vec<_>>()
                );

                let content = match FileConfigStore::read_content(&path) {
                    Ok(c) => c,
                    Err(e) => {
                        log::error!("动态配置热重载读取失败: {:?}", e);
                        continue;
                    }
                };
                if last_content.as_deref() == Some(content.as_str()) {
                    log::debug!("动态配置文件 [path={:?}] 内容未变化，跳过本次热重载", path);
                    continue;
                }

                *initial_cache.lock() = None;

                match FileConfigStore::parse_content(&content, &path) {
                    Ok(new) => {
                        last_content = Some(content);
                        let events = if prev_reliable {
                            diff_configs(&prev, &new)
                        } else {
                            prev_reliable = true;
                            vec![ConfigEvent::FullReload(new.clone())]
                        };
                        let new_arc = Arc::new(new);
                        prev = (*new_arc).clone();
                        if !events.is_empty() {
                            let _ = event_tx.send(ConfigNotification {
                                config: new_arc,
                                events,
                            });
                        }
                    }
                    Err(e) => {
                        // 无论解析成功与否均更新 last_content，避免配置文件损坏期间
                        // 目录内其他文件变动事件反复触发对未变损坏内容的重复解析和错误日志刷屏。
                        last_content = Some(content);
                        log::error!("动态配置热重载扫描失败: {:?}", e);
                    }
                }
            }

            log::info!("动态配置监听线程已退出");
        })
        .context("启动配置文件监听线程失败")?;

    Ok((cache_to_return, handle))
}
