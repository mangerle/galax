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
//! - **事件对账去重**：在阻塞线程池内完成原始内容指纹判断与解析，跳过自身写入回环、
//!   重复内容与断线对账重放。
//! - **传输层解耦**：[`EtcdWatchTransport`] 将 etcd 协议事件抽象为最小状态机输入，
//!   生产实现直接封装 etcd v3 `Client`，测试实现可在无网络环境下确定性覆盖创建失败重试、
//!   流关闭对账、续订起点与停机清理分支。
//!
//! # 权衡
//! - 配置变更属于低频冷路径，未对同一响应批次内多个 Put 事件做合并解析；
//!   保持顺序处理以换取实现简单与事件顺序确定性。
//! - 键被删除时保留当前已加载快照，避免误删导致全量路由瞬间清空；
//!   该语义与进程重启后“键不存在按空配置启动”不同，属于运行期安全降级策略。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use etcd_client::{Client, EventType, WatchOptions, WatchStream};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::parse_dynamic_config;
use crate::store::change::ChangeEmitter;
use crate::store::contracts::{ConfigRevision, ConfigStoreResult, RetryBackoff};
use galax_common::sleep_or_shutdown;

use super::{ETCD_OP_TIMEOUT, fetch_key_state, revision_from_i64};

/// 重连最小退避。
const RECONNECT_MIN_DELAY: Duration = Duration::from_secs(1);
/// 重连最大退避。
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);
/// 单次监听会话持续超过该时长后，认为连接健康并把退避重置回最小值。
const RECONNECT_RESET_AFTER: Duration = Duration::from_secs(10);
/// 退避随机抖动上限，避免多节点同时重连。
const RECONNECT_JITTER_MAX_MS: u64 = 500;

/// Watch 重连退避策略集合，允许测试注入零延迟策略避免真实等待。
#[derive(Debug, Clone, Copy)]
pub(super) struct WatchRetryPolicy {
    pub(super) min_delay: Duration,
    pub(super) max_delay: Duration,
    pub(super) reset_after: Duration,
    pub(super) jitter_max_ms: u64,
}

impl Default for WatchRetryPolicy {
    fn default() -> Self {
        Self {
            min_delay: RECONNECT_MIN_DELAY,
            max_delay: RECONNECT_MAX_DELAY,
            reset_after: RECONNECT_RESET_AFTER,
            jitter_max_ms: RECONNECT_JITTER_MAX_MS,
        }
    }
}

/// 从 etcd 协议层抽象出的单条 Watch 事件。
#[derive(Debug, Clone)]
pub(super) enum WatchEventData {
    /// 键值写入或更新，携带完整 YAML 内容与 `mod_revision`。
    Put {
        content: String,
        revision: ConfigRevision,
    },
    /// 键被删除，运行期保留当前已加载快照。
    Delete,
}

/// 单次 Watch 流读取结果。
pub(super) enum WatchBatch {
    /// 一批有序事件。
    Events(Vec<WatchEventData>),
    /// 服务端取消监听（可能发生日志压缩）。
    Canceled(String),
    /// 监听流正常关闭。
    Closed,
    /// 读取监听流失败。
    Failed(String),
}

/// 断线重连对账所需的最小键状态快照。
pub(super) struct WatchResyncState {
    /// 键存在时的完整 YAML 内容与 `mod_revision`
    pub(super) value: Option<(String, ConfigRevision)>,
    /// 响应头携带的集群当前 revision，用于计算续订起点
    pub(super) header_revision: i64,
}

/// etcd Watch 传输层抽象。
#[async_trait]
pub(super) trait EtcdWatchTransport: Send + Sync {
    /// 读取当前键值状态用于断线对账。
    async fn fetch_state(&self, key: &str) -> ConfigStoreResult<WatchResyncState>;

    /// 按指定起始 revision 建立一次 Watch 会话。
    async fn open_stream(
        &self,
        key: &str,
        start_revision: i64,
    ) -> Result<Box<dyn EtcdWatchStream>, String>;
}

/// 单条 Watch 流抽象。
#[async_trait]
pub(super) trait EtcdWatchStream: Send {
    /// 读取下一批事件或返回流终止原因。
    async fn next_batch(&mut self) -> WatchBatch;
}

/// 生产 etcd 客户端实现的 Watch 流适配器。
struct EtcdClientWatchStream {
    key: String,
    stream: WatchStream,
}

#[async_trait]
impl EtcdWatchTransport for Client {
    async fn fetch_state(&self, key: &str) -> ConfigStoreResult<WatchResyncState> {
        let state = fetch_key_state(self, key).await?;
        Ok(WatchResyncState {
            value: state
                .value
                .map(|value| (value.content, revision_from_i64(value.mod_revision))),
            header_revision: state.header_revision,
        })
    }

    async fn open_stream(
        &self,
        key: &str,
        start_revision: i64,
    ) -> Result<Box<dyn EtcdWatchStream>, String> {
        let mut client = self.clone();
        let options = WatchOptions::new().with_start_revision(start_revision);
        let stream = client
            .watch(key.to_string(), Some(options))
            .await
            .map_err(|error| format!("建立监听失败: {error}"))?;
        Ok(Box::new(EtcdClientWatchStream {
            key: key.to_string(),
            stream,
        }))
    }
}

#[async_trait]
impl EtcdWatchStream for EtcdClientWatchStream {
    async fn next_batch(&mut self) -> WatchBatch {
        loop {
            match self.stream.message().await {
                Ok(Some(response)) => {
                    if response.canceled() {
                        return WatchBatch::Canceled(format!(
                            "服务端取消监听(可能发生日志压缩): {}",
                            response.cancel_reason()
                        ));
                    }
                    if response.created() {
                        continue;
                    }
                    let mut events = Vec::with_capacity(response.events().len());
                    for event in response.events() {
                        match event.event_type() {
                            EventType::Put => {
                                let Some(kv) = event.kv() else {
                                    continue;
                                };
                                let content = match kv.value_str() {
                                    Ok(value) => value.to_string(),
                                    Err(error) => {
                                        log::warn!(
                                            "etcd 配置变更值不是合法 UTF-8，保留旧快照 [key={}, error={}]",
                                            self.key,
                                            error
                                        );
                                        continue;
                                    }
                                };
                                events.push(WatchEventData::Put {
                                    content,
                                    revision: revision_from_i64(kv.mod_revision()),
                                });
                            }
                            EventType::Delete => events.push(WatchEventData::Delete),
                        }
                    }
                    return WatchBatch::Events(events);
                }
                Ok(None) => return WatchBatch::Closed,
                Err(error) => return WatchBatch::Failed(format!("监听流读取失败: {error}")),
            }
        }
    }
}

/// 后台监听任务与写路径共享的上下文。
pub(super) struct EtcdWatchContext {
    pub(super) transport: Arc<dyn EtcdWatchTransport>,
    pub(super) key: String,
    pub(super) emitter: ChangeEmitter,
    pub(super) shutdown: CancellationToken,
}

impl EtcdWatchContext {
    /// 拉取键当前值并同步到广播通道；返回用于续订的最新集群 revision。
    pub(super) async fn resync(&self) -> ConfigStoreResult<i64> {
        let state = self.transport.fetch_state(&self.key).await?;
        match state.value {
            Some((content, revision)) => {
                process_external_content(self.emitter.clone(), self.key.clone(), content, revision)
                    .await;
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
    spawn_watch_task_with_policy(ctx, start_revision, WatchRetryPolicy::default())
}

/// 以指定重连策略启动 Watch 后台任务（供测试注入零延迟策略）。
pub(super) fn spawn_watch_task_with_policy(
    ctx: EtcdWatchContext,
    start_revision: i64,
    policy: WatchRetryPolicy,
) -> JoinHandle<()> {
    tokio::spawn(run_watch_loop(ctx, start_revision, policy))
}

async fn run_watch_loop(ctx: EtcdWatchContext, start_revision: i64, policy: WatchRetryPolicy) {
    // `None` 表示当前没有可信续订 revision，必须先完成一次全量对账后才能建立 Watch，
    // 严禁以 start_revision=0 重连（etcd 语义为从当前 revision 开始，会永久跳过断线变更）。
    let mut next_revision: Option<i64> = Some(start_revision);
    let mut backoff = RetryBackoff::new(policy.min_delay, policy.max_delay, policy.jitter_max_ms);
    loop {
        if ctx.shutdown.is_cancelled() {
            log::info!("etcd 配置监听任务收到停机信号，退出");
            break;
        }
        if next_revision.is_none() {
            log::warn!(
                "etcd 配置监听缺少可信续订 revision，先执行全量对账 [key={}]",
                ctx.key
            );
            match ctx.resync().await {
                Ok(header_revision) => {
                    next_revision = Some(watch_start_revision(header_revision));
                    // 对账成功说明服务端已恢复，立即以 header_revision + 1 续订
                    backoff.reset();
                    continue;
                }
                Err(error) => {
                    log::warn!(
                        "etcd 配置重新同步失败，暂不建立监听并稍后重试 [key={}, error={}]",
                        ctx.key,
                        error
                    );
                    let delay = backoff.next_delay();
                    if !sleep_or_shutdown(&ctx.shutdown, delay).await {
                        break;
                    }
                    continue;
                }
            }
        }
        let Some(current_revision) = next_revision else {
            continue;
        };
        let session_started = Instant::now();
        match watch_once(&ctx, current_revision).await {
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
                if session_started.elapsed() >= policy.reset_after {
                    backoff.reset();
                }
                log::warn!(
                    "etcd 配置监听中断({reason})，准备全量对账 [key={}]",
                    ctx.key
                );
                next_revision = None;
            }
        }
    }
}

/// 建立一次 Watch 流并持续处理事件，直到停机或流终止。
async fn watch_once(ctx: &EtcdWatchContext, start_revision: i64) -> WatchExit {
    let opened = tokio::select! {
        _ = ctx.shutdown.cancelled() => return WatchExit::Shutdown,
        result = tokio::time::timeout(
            ETCD_OP_TIMEOUT,
            ctx.transport.open_stream(&ctx.key, start_revision),
        ) => result,
    };
    let mut stream = match opened {
        Ok(Ok(stream)) => stream,
        Ok(Err(reason)) => return WatchExit::CreateFailed(reason),
        Err(_) => {
            return WatchExit::CreateFailed(format!(
                "建立监听超时({}ms)",
                ETCD_OP_TIMEOUT.as_millis()
            ));
        }
    };
    loop {
        let batch = tokio::select! {
            _ = ctx.shutdown.cancelled() => return WatchExit::Shutdown,
            batch = stream.next_batch() => batch,
        };
        match batch {
            WatchBatch::Events(events) => {
                for event in events {
                    handle_event(ctx, event).await;
                }
            }
            WatchBatch::Canceled(reason) => return WatchExit::StreamClosed(reason),
            WatchBatch::Closed => return WatchExit::StreamClosed("监听流已关闭".to_string()),
            WatchBatch::Failed(reason) => return WatchExit::StreamClosed(reason),
        }
    }
}

/// 处理单条 Watch 事件。
async fn handle_event(ctx: &EtcdWatchContext, event: WatchEventData) {
    match event {
        WatchEventData::Put { content, revision } => {
            process_external_content(ctx.emitter.clone(), ctx.key.clone(), content, revision).await;
        }
        WatchEventData::Delete => {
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
async fn process_external_content(
    emitter: ChangeEmitter,
    key: String,
    content: String,
    revision: ConfigRevision,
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

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use parking_lot::Mutex;

    use super::*;
    use crate::store::contracts::ConfigChange;

    fn yaml_with_route(route_id: &str) -> String {
        format!(
            "routes:\n  - id: {route_id}\n    uri: lb://{route_id}\n    predicates:\n      path:\n        - \"/{route_id}/**\"\nglobal_plugins: []\nservices: {{}}\n"
        )
    }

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

    enum ScriptedOpen {
        Fail(String),
        Stream {
            batches: Vec<WatchBatch>,
            close_after: bool,
        },
    }

    struct FakeStream {
        batches: VecDeque<WatchBatch>,
        close_after: bool,
    }

    #[async_trait]
    impl EtcdWatchStream for FakeStream {
        async fn next_batch(&mut self) -> WatchBatch {
            if let Some(batch) = self.batches.pop_front() {
                return batch;
            }
            if self.close_after {
                return WatchBatch::Closed;
            }
            std::future::pending().await
        }
    }

    struct FakeTransport {
        states: Mutex<VecDeque<ConfigStoreResult<WatchResyncState>>>,
        opens: Mutex<VecDeque<ScriptedOpen>>,
        starts: Mutex<Vec<i64>>,
    }

    #[async_trait]
    impl EtcdWatchTransport for FakeTransport {
        async fn fetch_state(&self, _key: &str) -> ConfigStoreResult<WatchResyncState> {
            self.states.lock().pop_front().unwrap_or_else(|| {
                Err(crate::StoreError::Backend(
                    "测试重连对账状态队列已耗尽".to_string(),
                ))
            })
        }

        async fn open_stream(
            &self,
            _key: &str,
            start_revision: i64,
        ) -> Result<Box<dyn EtcdWatchStream>, String> {
            self.starts.lock().push(start_revision);
            let script = self.opens.lock().pop_front();
            match script {
                Some(ScriptedOpen::Fail(reason)) => Err(reason),
                Some(ScriptedOpen::Stream {
                    batches,
                    close_after,
                }) => Ok(Box::new(FakeStream {
                    batches: batches.into(),
                    close_after,
                })),
                None => Err("测试 Watch 打开脚本已耗尽".to_string()),
            }
        }
    }

    #[tokio::test]
    async fn watch_loop_retries_reconnects_resyncs_and_stops_on_shutdown() {
        let emitter = ChangeEmitter::new();
        let mut rx = emitter.subscribe();
        let shutdown = CancellationToken::new();
        let transport = Arc::new(FakeTransport {
            states: Mutex::new(VecDeque::from([Ok(WatchResyncState {
                value: Some((yaml_with_route("b"), 12)),
                header_revision: 12,
            })])),
            opens: Mutex::new(VecDeque::from([
                ScriptedOpen::Fail("建立监听失败: 模拟首次连接失败".to_string()),
                ScriptedOpen::Stream {
                    batches: vec![WatchBatch::Events(vec![WatchEventData::Put {
                        content: yaml_with_route("a"),
                        revision: 11,
                    }])],
                    close_after: true,
                },
                ScriptedOpen::Stream {
                    batches: vec![WatchBatch::Events(vec![
                        WatchEventData::Put {
                            content: yaml_with_route("c"),
                            revision: 13,
                        },
                        WatchEventData::Delete,
                    ])],
                    close_after: false,
                },
            ])),
            starts: Mutex::new(Vec::new()),
        });
        let ctx = EtcdWatchContext {
            transport: transport.clone(),
            key: "/test/key".to_string(),
            emitter,
            shutdown: shutdown.clone(),
        };
        let policy = WatchRetryPolicy {
            min_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            reset_after: Duration::from_secs(3600),
            jitter_max_ms: 0,
        };
        let task = spawn_watch_task_with_policy(ctx, 10, policy);

        let first = rx.recv().await.expect("首个 Put 事件应广播快照");
        let second = rx.recv().await.expect("断线对账内容应广播快照");
        let third = rx.recv().await.expect("续订后的 Put 事件应广播快照");
        let revisions = [first, second, third].map(|change| match change {
            ConfigChange::Snapshot { revision, .. } => revision,
            ConfigChange::Invalidated => panic!("etcd Watch 不应广播失效事件"),
        });
        assert_eq!(
            revisions,
            [11, 12, 13],
            "重试、对账与续订事件应保持正确修订号顺序"
        );
        assert_eq!(
            *transport.starts.lock(),
            vec![10, 10, 13],
            "创建失败应由同一 revision 重试，断线对账后应从 header_revision + 1 续订"
        );
        assert!(rx.try_recv().is_err(), "删除事件不得清空或广播新快照");

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("监听任务应响应停机信号优雅退出")
            .expect("监听任务不应 panic");
    }

    #[tokio::test]
    async fn watch_loop_never_reopens_at_zero_when_resync_fails() {
        let emitter = ChangeEmitter::new();
        let mut rx = emitter.subscribe();
        let shutdown = CancellationToken::new();
        let transport = Arc::new(FakeTransport {
            states: Mutex::new(VecDeque::from([
                Err(crate::StoreError::Backend(
                    "模拟 etcd 短暂不可用".to_string(),
                )),
                Ok(WatchResyncState {
                    value: Some((yaml_with_route("recovered"), 20)),
                    header_revision: 20,
                }),
            ])),
            opens: Mutex::new(VecDeque::from([
                ScriptedOpen::Stream {
                    batches: vec![WatchBatch::Closed],
                    close_after: true,
                },
                ScriptedOpen::Stream {
                    batches: vec![WatchBatch::Events(vec![WatchEventData::Put {
                        content: yaml_with_route("after-recovery"),
                        revision: 21,
                    }])],
                    close_after: false,
                },
            ])),
            starts: Mutex::new(Vec::new()),
        });
        let ctx = EtcdWatchContext {
            transport: transport.clone(),
            key: "/test/key-resync".to_string(),
            emitter,
            shutdown: shutdown.clone(),
        };
        let policy = WatchRetryPolicy {
            min_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
            reset_after: Duration::from_secs(3600),
            jitter_max_ms: 0,
        };
        let task = spawn_watch_task_with_policy(ctx, 10, policy);

        let first = rx.recv().await.expect("对账恢复后应广播最新快照");
        let second = rx.recv().await.expect("恢复后续订事件应广播");
        let revisions = [first, second].map(|change| match change {
            ConfigChange::Snapshot { revision, .. } => revision,
            ConfigChange::Invalidated => panic!("etcd Watch 不应广播失效事件"),
        });
        assert_eq!(revisions, [20, 21]);
        assert_eq!(
            *transport.starts.lock(),
            vec![10, 21],
            "resync 失败期间不得以 0 作为 start_revision 重连"
        );
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("监听任务应响应停机信号")
            .expect("监听任务不应 panic");
    }
}
