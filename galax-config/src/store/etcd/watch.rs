//! etcd Watch 订阅与重连状态机。
//!
//! # 设计原理（Why）
//! - **单会话职责收敛**：[`watch_once`] 只负责建立一条 Watch 流并顺序处理事件，
//!   监听创建失败、服务端取消、流关闭与读取错误统一转换为 [`WatchExit`]；
//!   [`run_watch_loop`] 在外层管理重连退避、全量对账与续订 revision，避免多层嵌套。
//! - **断线对账防漏**：流中断后先重新读取当前键值与集群 revision，再以
//!   `header_revision + 1` 续订，断线期间的写入不会丢失。
//! - **重连退避与抖动**：连续失败指数退避（1s 到 30s）并叠加随机抖动，避免多节点
//!   同时重连打爆 etcd；稳定运行超过阈值后重置退避，避免长期故障期间持续高频重连。
//! - **事件对账去重**：通过最近观测内容指纹跳过自身写入回环与重复内容。
//!
//! # 权衡
//! - 配置变更属于低频冷路径，未对同一响应批次内多个 Put 事件做合并解析；
//!   保持顺序处理以换取实现简单与事件顺序确定性。
//! - 键被删除时保留当前已加载快照，避免误删导致全量路由瞬间清空；
//!   该语义与进程重启后“键不存在按空配置启动”不同，属于运行期安全降级策略。

use std::time::{Duration, Instant};

use etcd_client::{Client, Event, EventType, WatchOptions};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::parse_dynamic_config;
use crate::store::change::ChangeEmitter;
use crate::store::contracts::{ConfigStoreResult, RetryBackoff};

use super::{ETCD_OP_TIMEOUT, fetch_key_state, revision_from_i64};

/// 重连最小退避。
const RECONNECT_MIN_DELAY: Duration = Duration::from_secs(1);
/// 重连最大退避。
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);
/// 单次监听会话持续超过该时长后，认为连接健康并把退避重置回最小值。
const RECONNECT_RESET_AFTER: Duration = Duration::from_secs(10);
/// 退避随机抖动上限，避免多节点同时重连。
const RECONNECT_JITTER_MAX_MS: u64 = 500;

/// 后台监听任务与写路径共享的上下文。
pub(super) struct EtcdWatchContext {
    pub(super) client: Client,
    pub(super) key: String,
    pub(super) emitter: ChangeEmitter,
    pub(super) shutdown: CancellationToken,
}

impl EtcdWatchContext {
    /// 拉取键当前值并同步到广播通道；返回用于续订的最新集群 revision。
    pub(super) async fn resync(&self) -> ConfigStoreResult<i64> {
        let state = fetch_key_state(&self.client, &self.key).await?;
        match state.value {
            Some(value) => {
                let revision = revision_from_i64(value.mod_revision);
                handle_external_content(self, value.content, revision).await;
            }
            None => log::warn!(
                "etcd 配置键不存在，保留当前已加载快照继续服务 [key={}]",
                self.key
            ),
        }
        Ok(state.header_revision)
    }
}

/// 单条 Watch 监听会话的退出原因。
enum WatchExit {
    /// 收到全局停机信号。
    Shutdown,
    /// 建立 Watch 流失败或超时。
    CreateFailed(String),
    /// Watch 流建立后中断/关闭/被服务端取消。
    StreamClosed(String),
}

/// 将读取到的集群 revision 转换为 Watch 起始 revision；未知 revision 时交由 etcd 从当前开始监听。
pub(super) fn watch_start_revision(header_revision: i64) -> i64 {
    if header_revision > 0 {
        header_revision.saturating_add(1)
    } else {
        0
    }
}

pub(super) fn spawn_watch_task(ctx: EtcdWatchContext, start_revision: i64) -> JoinHandle<()> {
    tokio::spawn(run_watch_loop(ctx, start_revision))
}

async fn run_watch_loop(ctx: EtcdWatchContext, start_revision: i64) {
    let mut next_revision = start_revision;
    let mut backoff = RetryBackoff::new(
        RECONNECT_MIN_DELAY,
        RECONNECT_MAX_DELAY,
        RECONNECT_JITTER_MAX_MS,
    );
    loop {
        if ctx.shutdown.is_cancelled() {
            log::info!("etcd 配置监听任务收到停机信号，退出");
            break;
        }
        let session_started = Instant::now();
        match watch_once(&ctx, next_revision).await {
            WatchExit::Shutdown => {
                log::info!("etcd 配置监听任务收到停机信号，退出");
                break;
            }
            WatchExit::CreateFailed(reason) => {
                let delay = backoff.next_delay();
                log::warn!(
                    "etcd 配置监听创建失败({reason})，{}ms 后重连 [key={}]",
                    delay.as_millis(),
                    ctx.key
                );
                if !sleep_or_shutdown(&ctx.shutdown, delay).await {
                    break;
                }
            }
            WatchExit::StreamClosed(reason) => {
                if session_started.elapsed() >= RECONNECT_RESET_AFTER {
                    backoff.reset();
                }
                log::warn!("etcd 配置监听中断({reason})，重新同步 [key={}]", ctx.key);
                match ctx.resync().await {
                    Ok(header_revision) => next_revision = watch_start_revision(header_revision),
                    Err(error) => log::warn!(
                        "etcd 配置重新同步失败，保留旧快照并稍后重试 [key={}, error={}]",
                        ctx.key,
                        error
                    ),
                }
                let delay = backoff.next_delay();
                if !sleep_or_shutdown(&ctx.shutdown, delay).await {
                    break;
                }
            }
        }
    }
}

/// 建立一次 Watch 流并持续处理事件，直到停机或流终止。
async fn watch_once(ctx: &EtcdWatchContext, start_revision: i64) -> WatchExit {
    let mut client = ctx.client.clone();
    let options = WatchOptions::new().with_start_revision(start_revision);
    let created = tokio::select! {
        _ = ctx.shutdown.cancelled() => return WatchExit::Shutdown,
        result = tokio::time::timeout(
            ETCD_OP_TIMEOUT,
            client.watch(ctx.key.clone(), Some(options)),
        ) => result,
    };
    let mut stream = match created {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => return WatchExit::CreateFailed(format!("建立监听失败: {error}")),
        Err(_) => {
            return WatchExit::CreateFailed(format!(
                "建立监听超时({}ms)",
                ETCD_OP_TIMEOUT.as_millis()
            ));
        }
    };
    loop {
        let message = tokio::select! {
            _ = ctx.shutdown.cancelled() => return WatchExit::Shutdown,
            result = stream.message() => result,
        };
        match message {
            Ok(Some(response)) => {
                if response.canceled() {
                    return WatchExit::StreamClosed(format!(
                        "服务端取消监听(可能发生日志压缩): {}",
                        response.cancel_reason()
                    ));
                }
                if response.created() {
                    continue;
                }
                for event in response.events() {
                    handle_event(ctx, event).await;
                }
            }
            Ok(None) => return WatchExit::StreamClosed("监听流已关闭".to_string()),
            Err(error) => return WatchExit::StreamClosed(format!("监听流读取失败: {error}")),
        }
    }
}

/// 处理单条 Watch 事件。
async fn handle_event(ctx: &EtcdWatchContext, event: &Event) {
    match event.event_type() {
        EventType::Put => {
            let Some(kv) = event.kv() else {
                return;
            };
            let content = match kv.value_str() {
                Ok(value) => value.to_string(),
                Err(error) => {
                    log::warn!(
                        "etcd 配置变更值不是合法 UTF-8，保留旧快照 [key={}, error={}]",
                        ctx.key,
                        error
                    );
                    return;
                }
            };
            let revision = revision_from_i64(kv.mod_revision());
            handle_external_content(ctx, content, revision).await;
        }
        EventType::Delete => {
            log::warn!(
                "etcd 配置键被删除，保留当前已加载快照继续服务 [key={}]",
                ctx.key
            );
        }
    }
}

/// 处理来自 Watch 或重连对账的最新内容：指纹去重 → 解析校验 → 广播带修订号快照。
///
/// 大配置的指纹计算、重复解析判断与 YAML 解析统一卸载到阻塞线程池，且内容所有权
/// 一次性移入任务中复用，消除异步工作线程扫描与整份内容克隆的双重开销。
async fn handle_external_content(ctx: &EtcdWatchContext, content: String, revision: u64) {
    process_external_content(ctx.emitter.clone(), ctx.key.clone(), content, revision).await;
}

/// 在阻塞线程池执行外部内容去重、解析与广播。
async fn process_external_content(
    emitter: ChangeEmitter,
    key: String,
    content: String,
    revision: u64,
) {
    let parsed = tokio::task::spawn_blocking(move || {
        let fingerprint = ChangeEmitter::fingerprint(&content);
        if emitter.is_fingerprint_known(fingerprint) {
            return;
        }
        match parse_dynamic_config(&content) {
            Ok(config) => {
                emitter.emit_parsed_content(fingerprint, config, revision);
            }
            Err(error) => {
                // 记录已观测内容，避免断线重连对账反复解析同一份非法配置刷屏；
                // 内容变化后指纹不同，仍会重新解析并尝试热更新。
                emitter.mark_fingerprint_seen(fingerprint);
                log::warn!(
                    "etcd 动态配置热更新解析或校验失败，保留旧快照 [key={}, error={}]",
                    key,
                    error
                );
            }
        }
    })
    .await;
    if let Err(error) = parsed {
        log::error!("etcd 动态配置解析任务异常退出: {error}");
    }
}

/// 可取消退避等待；返回 `false` 表示等待期间收到了停机信号。
async fn sleep_or_shutdown(shutdown: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => true,
        _ = shutdown.cancelled() => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::contracts::ConfigChange;

    #[tokio::test]
    async fn external_content_deduplicates_and_records_invalid_payload() {
        let emitter = ChangeEmitter::new();
        let mut rx = emitter.subscribe();
        let valid = "routes: []\nglobal_plugins: []\nservices: {}\n".to_string();

        process_external_content(emitter.clone(), "test-key".to_string(), valid.clone(), 5).await;
        let change = rx.try_recv().expect("首次外部内容应广播快照");
        match change {
            ConfigChange::Snapshot { revision, .. } => assert_eq!(revision, 5),
            ConfigChange::Invalidated => panic!("etcd 推送不应广播失效事件"),
        }

        process_external_content(emitter.clone(), "test-key".to_string(), valid, 6).await;
        assert!(rx.try_recv().is_err(), "相同内容不应重复广播");

        let invalid = "routes: \"not-a-list\"\n".to_string();
        process_external_content(emitter.clone(), "test-key".to_string(), invalid.clone(), 7).await;
        assert!(
            emitter.is_content_known(&invalid),
            "非法内容应记录指纹以避免重复解析刷屏"
        );
        assert!(rx.try_recv().is_err(), "非法内容不得广播快照");
    }
}
