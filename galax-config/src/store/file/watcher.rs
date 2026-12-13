use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, TrySendError};
use std::time::Duration;

use anyhow::Result;
use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::super::contracts::{ChangeMask, ConfigNotification, DiscoveryDiff, diff_configs};
use crate::store::file::store::FileConfigStore;
use galax_model::DynamicConfig;

/// 计算用于挂载 inotify 监听的有效父目录。
pub(crate) fn effective_parent(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 判断防抖事件集合是否可能影响目标配置文件（含原子替换时的临时文件名）。
pub fn touches_target(
    events: &[notify_debouncer_mini::DebouncedEvent],
    target_path: &Path,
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

/// 启动文件监听线程(构造时调用一次)，返回线程停止句柄。
///
/// 初始缓存须由调用方在启动本线程**之前**完成读取与填充，避免线程先行清缓存后主线程回写旧值的竞态。
pub(crate) fn spawn_watcher(
    path: PathBuf,
    event_tx: broadcast::Sender<ConfigNotification>,
    initial_cache: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
    initial_content: Option<String>,
    initial_prev: Option<Arc<DynamicConfig>>,
    shutdown_token: CancellationToken,
) -> Result<JoinHandle<()>> {
    let parent = effective_parent(&path);

    // 有界同步通道(容量 16):防止目录高频变动在消费侧阻塞时无限积压
    let (raw_tx, raw_rx) = std::sync::mpsc::sync_channel(16);
    let rescan_requested = Arc::new(AtomicBool::new(false));
    let rescan_for_callback = rescan_requested.clone();
    let mut debouncer = new_debouncer(Duration::from_millis(300), move |res| {
        if let Err(TrySendError::Full(_)) = raw_tx.try_send(res) {
            // 回调线程绝不阻塞；通道满时由消费线程在下一轮强制重扫最新文件内容。
            rescan_for_callback.store(true, Ordering::Release);
        }
    })
    .map_err(|e| anyhow::anyhow!("构造文件监听 debouncer 失败: {:?}", e))?;
    debouncer
        .watcher()
        .watch(&parent, RecursiveMode::NonRecursive)
        .map_err(|e| anyhow::anyhow!("监听单文件父目录 {:?} 失败: {:?}", parent, e))?;

    log::info!(
        "动态配置文件监听器已启动 [path={:?}, parent={:?}]",
        path,
        parent
    );

    let handle = tokio::task::spawn_blocking(move || {
        let _debouncer = debouncer;
        let mut prev = initial_prev;
        let mut last_content = initial_content;
        let mut sequence = 0u64;

        loop {
            if shutdown_token.is_cancelled() {
                break;
            }
            let res = match raw_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(res) => Some(res),
                Err(RecvTimeoutError::Timeout) => {
                    if rescan_requested.swap(false, Ordering::AcqRel) {
                        None
                    } else {
                        continue;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if shutdown_token.is_cancelled() {
                break;
            }
            let events = match res {
                Some(res) => res.unwrap_or_else(|errs| {
                    log::error!(
                        "动态配置文件监听事件异常(疑似 inotify 队列溢出,强制重扫): {:?}",
                        errs
                    );
                    Vec::new()
                }),
                None => Vec::new(),
            };

            if !touches_target(&events, &path) {
                continue;
            }

            let content = match FileConfigStore::read_content(&path) {
                Ok(c) => c,
                Err(e) => {
                    log::error!("动态配置热重载读取失败: {:?}", e);
                    continue;
                }
            };
            if last_content.as_deref() == Some(content.as_str()) {
                continue;
            }

            *initial_cache.lock() = None;

            match FileConfigStore::parse_content(&content, &path) {
                Ok(new) => {
                    last_content = Some(content);
                    let new_arc = Arc::new(new);
                    let (mask, discovery) = match prev.as_ref() {
                        Some(p) => diff_configs(p, &new_arc),
                        None => (ChangeMask::FULL_RELOAD, DiscoveryDiff::default()),
                    };
                    if !mask.is_empty() {
                        sequence = sequence.saturating_add(1);
                        let sent = event_tx
                            .send(ConfigNotification {
                                local_revision: sequence,
                                config: new_arc.clone(),
                                mask,
                                discovery,
                            })
                            .is_ok();
                        if sent {
                            prev = Some(new_arc);
                        }
                    } else {
                        prev = Some(new_arc);
                    }
                }
                Err(e) => {
                    last_content = Some(content);
                    log::error!("动态配置热重载扫描失败: {:?}", e);
                }
            }
        }

        log::info!("动态配置监听线程已退出");
    });
    Ok(handle)
}
