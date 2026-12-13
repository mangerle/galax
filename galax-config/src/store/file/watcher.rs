use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEvent, DebouncedEventBatch, Debouncer, new_debouncer,
};
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::super::contracts::{ConfigNotification, content_fingerprint, notify_external_snapshot};
use crate::store::file::store::FileConfigStore;
use galax_model::DynamicConfig;

/// 单文件防抖变更监听器。
///
/// # 设计原理（Why）
/// 将单文件父目录计算、`new_debouncer` 回调装配以及 `notify-debouncer-mini 0.8` 的
/// `DebouncedEventBatch::Events` / `DebouncedEventBatch::Rescan` 统一封装为 RAII 句柄，
/// 供动态配置与启动配置热更新共用，消除两处重复的监听模板与事件丢失盲区。
pub struct SingleFileWatcher {
    _debouncer: Debouncer<RecommendedWatcher>,
    change_notify: Arc<Notify>,
}

impl SingleFileWatcher {
    /// 启动对指定配置文件的单文件防抖监听（监听其父目录并按文件名过滤）。
    ///
    /// # Errors
    /// 当无法初始化系统文件监听器或挂载父目录 watch 失败时返回错误。
    pub fn watch(path: &Path, label: &'static str) -> Result<Self> {
        let parent = effective_parent(path);
        let change_notify = Arc::new(Notify::new());
        let notify_for_cb = change_notify.clone();
        let target_for_cb = path.to_path_buf();

        let mut debouncer = new_debouncer(
            Duration::from_millis(300),
            move |res: DebounceEventResult| {
                if should_notify_for_result(&res, &target_for_cb, label) {
                    notify_for_cb.notify_one();
                }
            },
        )
        .map_err(|e| anyhow::anyhow!("构造{label}监听 debouncer 失败: {:?}", e))?;

        debouncer
            .watcher()
            .watch(&parent, RecursiveMode::NonRecursive)
            .map_err(|e| anyhow::anyhow!("监听{label}父目录 {:?} 失败: {:?}", parent, e))?;

        log::info!("{label}监听器已启动 [path={:?}, parent={:?}]", path, parent);

        Ok(Self {
            _debouncer: debouncer,
            change_notify,
        })
    }

    /// 异步等待下一次与目标文件相关的变更信号（取消安全）。
    pub async fn changed(&self) {
        self.change_notify.notified().await;
    }
}

/// 判定单次防抖回调结果是否需要唤醒上层执行重读。
fn should_notify_for_result(res: &DebounceEventResult, target_path: &Path, label: &str) -> bool {
    match res {
        Ok(DebouncedEventBatch::Events(events)) => touches_target(events, target_path),
        Ok(DebouncedEventBatch::Rescan) => {
            log::warn!("{label}监听队列发生事件丢失，触发强制重扫 [path={target_path:?}]");
            true
        }
        Ok(_) => {
            log::debug!("{label}收到未知防抖批次类型，保守触发重扫 [path={target_path:?}]");
            true
        }
        Err(err) => {
            log::error!("{label}监听事件异常(疑似 inotify 队列溢出，强制重扫): {err:?}");
            true
        }
    }
}

/// 计算用于挂载 inotify 监听的有效父目录。
pub(crate) fn effective_parent(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 判断防抖事件集合是否可能影响目标配置文件（含原子替换时的临时文件名）。
pub fn touches_target(events: &[DebouncedEvent], target_path: &Path) -> bool {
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
/// 使用 `notify` 回调 + `tokio::sync::Notify` 驱动纯异步等待，并将重读与 YAML 解析卸载到
/// `spawn_blocking`，避免阻塞 Tokio Worker；结合内容指纹去重屏蔽本地写回引发的自重读，
/// 且仅发送原始快照事件交由 `CachedConfigStore` 统一计算 diff。
pub(crate) fn spawn_watcher(
    path: PathBuf,
    event_tx: broadcast::Sender<ConfigNotification>,
    initial_cache: Arc<parking_lot::Mutex<Option<DynamicConfig>>>,
    last_fingerprint: Arc<parking_lot::Mutex<Option<(usize, u64)>>>,
    shutdown_token: CancellationToken,
) -> Result<JoinHandle<()>> {
    let watcher = SingleFileWatcher::watch(&path, "动态配置文件")?;

    let handle = tokio::spawn(async move {
        let _watcher = watcher;
        let seq = AtomicU64::new(0);

        loop {
            tokio::select! {
                _ = shutdown_token.cancelled() => break,
                _ = _watcher.changed() => {
                    let path_cloned = path.clone();
                    let cache_cloned = initial_cache.clone();
                    let fp_cloned = last_fingerprint.clone();
                    let parsed = tokio::task::spawn_blocking(move || {
                        let content = match FileConfigStore::read_content(&path_cloned) {
                            Ok(c) => c,
                            Err(e) => {
                                log::error!("动态配置热重载读取失败: {:?}", e);
                                return None;
                            }
                        };
                        let next_fp = content_fingerprint(&content);
                        if *fp_cloned.lock() == Some(next_fp) {
                            return None;
                        }
                        *cache_cloned.lock() = None;
                        match FileConfigStore::parse_content(&content, &path_cloned) {
                            Ok(new_cfg) => {
                                *fp_cloned.lock() = Some(next_fp);
                                Some(Arc::new(new_cfg))
                            }
                            Err(e) => {
                                *fp_cloned.lock() = Some(next_fp);
                                log::error!("动态配置热重载扫描失败: {:?}", e);
                                None
                            }
                        }
                    })
                    .await;

                    match parsed {
                        Ok(Some(new_cfg)) => notify_external_snapshot(&event_tx, &seq, new_cfg),
                        Ok(None) => {}
                        Err(e) => log::error!("动态配置热重载阻塞任务异常退出: {:?}", e),
                    }
                }
            }
        }

        log::info!("动态配置监听任务已退出");
    });
    Ok(handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify_debouncer_mini::DebouncedEventKind;

    #[test]
    fn rescan_and_error_batches_trigger_notification() {
        let target = Path::new("/etc/galax/gateway.yaml");
        let rescan: DebounceEventResult = Ok(DebouncedEventBatch::Rescan);
        assert!(should_notify_for_result(&rescan, target, "测试配置"));

        let err: DebounceEventResult = Err(notify::Error::generic("queue overflow"));
        assert!(should_notify_for_result(&err, target, "测试配置"));

        let unrelated: DebounceEventResult =
            Ok(DebouncedEventBatch::Events(vec![DebouncedEvent::new(
                PathBuf::from("/etc/galax/other.yaml"),
                DebouncedEventKind::Any,
            )]));
        assert!(!should_notify_for_result(&unrelated, target, "测试配置"));

        let related: DebounceEventResult =
            Ok(DebouncedEventBatch::Events(vec![DebouncedEvent::new(
                PathBuf::from("/etc/galax/.gateway.yaml.tmp"),
                DebouncedEventKind::Any,
            )]));
        assert!(should_notify_for_result(&related, target, "测试配置"));
    }
}
