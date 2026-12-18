use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_mini::{
    DebounceEventResult, DebouncedEvent, DebouncedEventBatch, Debouncer, new_debouncer,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::super::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource, RevisionClock};
use super::super::contracts::{ConfigStoreResult, StoreError};
use crate::store::file::store::FileConfigStore;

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

/// 判断防抖事件集合是否影响目标配置文件。
///
/// # 设计原理（Why）
/// 本地原子写会先在父目录创建临时文件再 rename 到目标路径。临时文件事件发生时
/// 目标文件仍为旧内容，若据此提前唤醒重读会把旧内容配上更新后的修订号，随后
/// 真正的 rename 事件反而可能被修订号/指纹机制丢弃。因此仅响应目标文件名本身
/// 的 create/modify/rename 事件，不把临时文件事件视为目标变更。
pub fn touches_target(events: &[DebouncedEvent], target_path: &Path) -> bool {
    if events.is_empty() {
        return true;
    }
    let Some(target_name) = target_path.file_name() else {
        return true;
    };
    events
        .iter()
        .any(|ev| ev.path.file_name().is_some_and(|name| name == target_name))
}

/// 本地文件事件驱动的配置变更源。
#[derive(Debug, Clone)]
pub struct FileChangeSource {
    path: PathBuf,
    revision_clock: RevisionClock,
    active_emitter: Arc<parking_lot::Mutex<Option<ChangeEmitter>>>,
}

impl FileChangeSource {
    /// 由 [`FileConfigStore::change_source`] 调用，共享同一文件路径、修订号时钟与指纹发射器。
    pub(crate) fn new_shared(
        path: PathBuf,
        revision_clock: RevisionClock,
        active_emitter: Arc<parking_lot::Mutex<Option<ChangeEmitter>>>,
    ) -> Self {
        Self {
            path,
            revision_clock,
            active_emitter,
        }
    }
}

#[async_trait]
impl ConfigChangeSource for FileChangeSource {
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
        *self.active_emitter.lock() = Some(emitter.clone());
        let watcher = SingleFileWatcher::watch(&self.path, "动态配置文件")
            .map_err(|error| StoreError::from_anyhow("启动动态配置文件监听", error))?;
        let path = self.path.clone();
        let revision_clock = self.revision_clock.clone();
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();
        let task = tokio::spawn(async move {
            let _watcher = watcher;
            loop {
                tokio::select! {
                    _ = task_shutdown.cancelled() => break,
                    _ = _watcher.changed() => {
                        // 在读取文件前预留修订号，使事件修订号与文件内容观测时序一致。
                        let revision = revision_clock.next_revision();
                        let path_cloned = path.clone();
                        let emitter_cloned = emitter.clone();
                        let parsed = tokio::task::spawn_blocking(move || {
                            let content = match FileConfigStore::read_content(&path_cloned) {
                                Ok(content) => content,
                                Err(error) => {
                                    log::error!("动态配置热重载读取失败: {:?}", error);
                                    return;
                                }
                            };
                            // 大配置只计算一次内容指纹，供去重、解析失败记录与广播三个阶段复用，
                            // 避免每次文件变更扫描多份内容；指纹语义与 ChangeEmitter 内部一致。
                            let fingerprint = ChangeEmitter::fingerprint(&content);
                            if emitter_cloned.is_fingerprint_known(fingerprint) {
                                return;
                            }
                            match FileConfigStore::parse_content(&content, &path_cloned) {
                                Ok(new_config) => {
                                    emitter_cloned.emit_parsed_content(
                                        fingerprint,
                                        new_config,
                                        revision,
                                    );
                                }
                                Err(error) => {
                                    emitter_cloned.mark_fingerprint_seen(fingerprint);
                                    log::error!("动态配置热重载扫描失败: {:?}", error);
                                }
                            }
                        })
                        .await;
                        if let Err(error) = parsed {
                            log::error!("动态配置热重载阻塞任务异常退出: {:?}", error);
                        }
                    }
                }
            }
            log::info!("动态配置监听任务已退出");
        });
        Ok(ChangeSubscription::new("动态配置文件监听", shutdown, task))
    }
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

        let temp_file: DebounceEventResult =
            Ok(DebouncedEventBatch::Events(vec![DebouncedEvent::new(
                PathBuf::from("/etc/galax/.gateway.yaml.1234.99.tmp"),
                DebouncedEventKind::Any,
            )]));
        assert!(
            !should_notify_for_result(&temp_file, target, "测试配置"),
            "临时文件创建事件不得提前唤醒读取旧目标内容"
        );
        let renamed_target: DebounceEventResult =
            Ok(DebouncedEventBatch::Events(vec![DebouncedEvent::new(
                target.to_path_buf(),
                DebouncedEventKind::Any,
            )]));
        assert!(should_notify_for_result(
            &renamed_target,
            target,
            "测试配置"
        ));

        let lock_file: DebounceEventResult =
            Ok(DebouncedEventBatch::Events(vec![DebouncedEvent::new(
                PathBuf::from("/etc/galax/.gateway.yaml.lock"),
                DebouncedEventKind::Any,
            )]));
        assert!(
            !should_notify_for_result(&lock_file, target, "测试配置"),
            "锁定文件变化不应触发配置重读"
        );
    }
}
