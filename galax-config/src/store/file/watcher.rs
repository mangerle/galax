use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use notify::RecursiveMode;
use notify_debouncer_mini::new_debouncer;
use tokio::sync::{Notify, broadcast};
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

/// 启动纯异步文件监听协程(构造时调用一次)，返回任务句柄。
///
/// # 设计原理（Why）
/// 使用 `notify` 回调 + `tokio::sync::Notify` 驱动纯异步任务，取代旧版常驻 `spawn_blocking`
/// 线程 + 200ms `recv_timeout` 轮询：零阻塞线程池占用、停机 0ms 响应、事件天然合并去重。
pub(crate) fn spawn_watcher(
    path: PathBuf,
    event_tx: broadcast::Sender<ConfigNotification>,
    initial_cache: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
    initial_content: Option<String>,
    initial_prev: Option<Arc<DynamicConfig>>,
    shutdown_token: CancellationToken,
) -> Result<JoinHandle<()>> {
    let parent = effective_parent(&path);
    let change_notify = Arc::new(Notify::new());
    let notify_for_cb = change_notify.clone();
    let target_for_cb = path.clone();

    let mut debouncer = new_debouncer(
        Duration::from_millis(300),
        move |res: notify_debouncer_mini::DebounceEventResult| match res {
            Ok(events) => {
                if touches_target(&events, &target_for_cb) {
                    notify_for_cb.notify_one();
                }
            }
            Err(errs) => {
                log::error!(
                    "动态配置文件监听事件异常(疑似 inotify 队列溢出,强制重扫): {:?}",
                    errs
                );
                notify_for_cb.notify_one();
            }
        },
    )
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

    let handle = tokio::spawn(async move {
        let _debouncer = debouncer;
        let mut prev = initial_prev;
        let mut last_content = initial_content;
        let mut sequence = 0u64;

        loop {
            tokio::select! {
                _ = shutdown_token.cancelled() => break,
                _ = change_notify.notified() => {
                    let content = match tokio::fs::read_to_string(&path).await {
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
            }
        }

        log::info!("动态配置监听任务已退出");
    });
    Ok(handle)
}
