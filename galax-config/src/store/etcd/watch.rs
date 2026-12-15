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

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use etcd_client::{Client, Event, EventType, WatchOptions};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::store::contracts::{content_fingerprint, notify_external_snapshot};
use crate::store::{ConfigNotification, ConfigStoreResult};

use super::{ContentFingerprint, ETCD_OP_TIMEOUT, fetch_key_state, parse_content};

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
    pub(super) event_tx: broadcast::Sender<ConfigNotification>,
    /// 仅监听任务使用的本地修订号序列。
    pub(super) seq: AtomicU64,
    pub(super) last_fingerprint: Arc<parking_lot::Mutex<Option<ContentFingerprint>>>,
    pub(super) shutdown: CancellationToken,
}

impl EtcdWatchContext {
    /// 拉取键当前值并同步到广播通道；返回用于续订的最新集群 revision。
    pub(super) async fn resync(&self) -> ConfigStoreResult<i64> {
        let state = fetch_key_state(&self.client, &self.key).await?;
        match state.value {
            Some(value) => handle_external_content(self, value.content).await,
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

/// 指数退避 + 随机抖动，限制重连频率并错峰。
pub(super) struct ReconnectBackoff {
    base: Duration,
    jitter_state: u64,
}

impl ReconnectBackoff {
    pub(super) fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let seed = nanos ^ (u64::from(std::process::id()) << 32) ^ 1;
        Self {
            base: RECONNECT_MIN_DELAY,
            jitter_state: seed,
        }
    }

    /// 返回本次等待时长，并推进下一档基础退避。
    pub(super) fn next_delay(&mut self) -> Duration {
        self.jitter_state = self
            .jitter_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let jitter_ms = (self.jitter_state >> 32) % RECONNECT_JITTER_MAX_MS;
        let delay = self.base + Duration::from_millis(jitter_ms);
        self.base = (self.base * 2).min(RECONNECT_MAX_DELAY);
        delay
    }

    /// 连接稳定后重置退避档位。
    pub(super) fn reset(&mut self) {
        self.base = RECONNECT_MIN_DELAY;
    }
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
    let mut backoff = ReconnectBackoff::new();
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
            handle_external_content(ctx, content).await;
        }
        EventType::Delete => {
            log::warn!(
                "etcd 配置键被删除，保留当前已加载快照继续服务 [key={}]",
                ctx.key
            );
        }
    }
}

/// 处理来自 Watch 或重连对账的最新内容：指纹去重 → 解析校验 → 广播快照。
async fn handle_external_content(ctx: &EtcdWatchContext, content: String) {
    let fingerprint = content_fingerprint(&content);
    if *ctx.last_fingerprint.lock() == Some(fingerprint) {
        return;
    }
    match parse_content(content, &ctx.key).await {
        Ok(config) => {
            *ctx.last_fingerprint.lock() = Some(fingerprint);
            notify_external_snapshot(&ctx.event_tx, &ctx.seq, Arc::new(config));
        }
        Err(error) => {
            // 记录已观测指纹，避免断线重连对账反复解析同一份非法配置刷屏；
            // 内容变化后指纹不同，仍会重新解析并尝试热更新。
            *ctx.last_fingerprint.lock() = Some(fingerprint);
            log::warn!(
                "etcd 动态配置热更新解析或校验失败，保留旧快照 [key={}, error={}]",
                ctx.key,
                error
            );
        }
    }
}

/// 可取消退避等待；返回 `false` 表示等待期间收到了停机信号。
async fn sleep_or_shutdown(shutdown: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(duration) => true,
        _ = shutdown.cancelled() => false,
    }
}
