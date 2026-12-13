//! MCP SSE 会话管理:session_id 分配 + 事件广播通道。
//!
//! SSE 传输(2024-11-05)是有状态的:GET 建连时分配 session_id 并建立事件通道,
//! POST 发消息时按 session_id 关联到对应 SSE 流,响应经通道异步推送(设计文档 §10)。
//!
//! 会话存储为进程级内存 `DashMap`,首期不做分布式同步(设计文档 §10.3)。

use dashmap::DashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::budget::{McpMemoryBudget, McpMemoryReservation};

/// 单个 SSE 会话队列字节上限（32MB）。
const MAX_SSE_SESSION_QUEUE_BYTES: usize = 32 * 1024 * 1024;

fn try_reserve_counter(counter: &AtomicUsize, limit: usize, bytes: usize) -> bool {
    if bytes == 0 {
        return true;
    }
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let Some(next) = current.checked_add(bytes) else {
            return false;
        };
        if next > limit {
            return false;
        }
        match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}

fn release_counter(counter: &AtomicUsize, bytes: usize) {
    if bytes == 0 {
        return;
    }
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_sub(bytes);
        match counter.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return,
            Err(actual) => current = actual,
        }
    }
}

/// SSE 事件:按 session_id 过滤,推送到对应 SSE 流。
#[derive(Debug, Clone)]
pub struct SseEvent {
    /// 目标会话 id。
    pub session_id: String,
    /// 事件类型(如 "endpoint"、"message"),为 `None` 时为默认事件。
    pub event: Option<&'static str>,
    /// 事件数据(JSON-RPC payload 或端点 URL 或注释文本)。
    pub data: String,
    /// 是否为注释帧 (以 `:` 开头,用于 SSE 心跳保活)。
    pub is_comment: bool,
    /// 队列字节预算租约；事件克隆共享同一租约，最后一个实例析构时归还。
    budget: Option<Arc<SseBudgetLease>>,
}

#[derive(Debug)]
struct SseBudgetLease {
    bytes: usize,
    session_bytes: Arc<AtomicUsize>,
    _queue_reservation: McpMemoryReservation,
}

impl Drop for SseBudgetLease {
    fn drop(&mut self) {
        release_counter(&self.session_bytes, self.bytes);
    }
}

impl SseEvent {
    /// 构造带类型的 SSE 事件。
    pub fn new_event(
        session_id: impl Into<String>,
        event: &'static str,
        data: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            event: Some(event),
            data: data.into(),
            is_comment: false,
            budget: None,
        }
    }

    /// 构造默认事件(无 `event` 字段)。
    pub fn new(session_id: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            event: None,
            data: data.into(),
            is_comment: false,
            budget: None,
        }
    }

    /// 构造注释帧 (如 `: ping\r\n\r\n`),用于 SSE 连接保活。
    pub fn new_comment(session_id: impl Into<String>, comment: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            event: None,
            data: comment.into(),
            is_comment: true,
            budget: None,
        }
    }

    /// 序列化为 SSE 帧字节，支持多行 data（按 W3C SSE 规范每一行都需要有 `data:` 前缀）。
    pub fn to_bytes(&self) -> Vec<u8> {
        let extra = self.event.map_or(0, |ty| 9 + ty.len()) + 16;
        let mut buf = Vec::with_capacity(self.data.len() + extra);
        if self.is_comment {
            if self.data.is_empty() {
                buf.extend_from_slice(b":\r\n\r\n");
            } else {
                for line in self.data.lines() {
                    buf.extend_from_slice(b": ");
                    buf.extend_from_slice(line.as_bytes());
                    buf.extend_from_slice(b"\r\n");
                }
                buf.extend_from_slice(b"\r\n");
            }
            return buf;
        }
        if let Some(ty) = self.event {
            buf.extend_from_slice(b"event: ");
            buf.extend_from_slice(ty.as_bytes());
            buf.extend_from_slice(b"\r\n");
        }
        if self.data.is_empty() {
            buf.extend_from_slice(b"data: \r\n");
        } else {
            for line in self.data.lines() {
                buf.extend_from_slice(b"data: ");
                buf.extend_from_slice(line.as_bytes());
                buf.extend_from_slice(b"\r\n");
            }
        }
        buf.extend_from_slice(b"\r\n");
        buf
    }
}

/// 会话注册表:session_id -> 会话通道。
///
/// GET 建连时 [`create`](Self::create) 分配 session_id,内部 spawn 一个 forwarder task,
/// 将入站通道(POST/响应推送 `try_send` 入队)的事件按入队顺序转发到出站通道(SSE GET 读取)。
/// forwarder 作为出站的唯一生产者,保证 SSE 流上事件顺序与推送入队顺序一致,避免同一会话
/// 多个并发 POST 各自 `tokio::spawn` 推送 task 导致的乱序(设计文档 §10)。
///
/// 通道采用 `tokio::sync::mpsc`:入站多生产者 `try_send`(同步入队,背压满时返回错误告警),
/// forwarder 单消费者 `send` 到出站(背压等待,不丢帧)。MCP 响应低频,入站容量 256 足以避免积压。
///
/// 重连复用(2024-11-05 SSE 规范):客户端断线重连可携带原 `?session_id=` 复用会话,
/// [`take_out_rx`](Self::take_out_rx) 换出新的出站通道交给新连接,forwarder 每轮从
/// 注册表读取当前出站发送端,事件自然流向新连接;代数(generation)机制保证旧连接
/// (已断)的清理不会误删被重连接管的会话。
#[derive(Clone, Default)]
pub struct SessionRegistry {
    sessions: Arc<DashMap<String, SessionChannels>>,
    /// 会话创建互斥:上限检查与插入原子化(check-then-act),
    /// 消除并发建连时 `len() >= MAX` 检查与 `insert` 之间的窗口。
    create_lock: Arc<parking_lot::Mutex<()>>,
    /// 根停机取消令牌:网关停机时触发所有 forwarder 任务优雅退出。
    shutdown: CancellationToken,
    /// 当前网关实例共享的 SSE 队列内存预算。
    queue_budget: McpMemoryBudget,
}

/// 单个会话的通道对:入站发送端(POST/响应推送) + 出站发送端(SSE GET 持有其接收端)。
///
/// `out_tx` 存于注册表而非由 forwarder 独占捕获:重连接管时
/// [`take_out_rx`](SessionRegistry::take_out_rx) 换出新出站通道,forwarder
/// 下一轮转发自动流向新连接。`generation` 为出站通道代数,每次被接管 +1,
/// 会话清理仅当代数匹配才真正删除(见 [`SessionRegistry::remove_if_generation`])。
struct SessionChannels {
    in_tx: mpsc::Sender<SseEvent>,
    out_tx: mpsc::Sender<SseEvent>,
    generation: u64,
    /// 当前会话已入队但尚未消费的事件字节数。
    queued_bytes: Arc<AtomicUsize>,
    /// 绑定生命周期的 forwarder 后台任务句柄，Drop 时自动中止防孤儿泄漏
    forwarder: tokio::task::JoinHandle<()>,
}

impl Drop for SessionChannels {
    fn drop(&mut self) {
        self.forwarder.abort();
    }
}

/// SSE 会话数上限:防恶意建连制造内存/task 泄漏型 DoS(设计文档 §10.3)。
/// 导出供 galax-core 复用(503 文案与告警日志不得另写死一份)。
pub const MAX_SSE_SESSIONS: usize = 10000;

impl SessionRegistry {
    pub fn new() -> Self {
        Self::with_queue_budget(McpMemoryBudget::new(64 * 1024 * 1024))
    }

    /// 使用网关实例级内存预算创建会话注册表。
    pub fn with_queue_budget(queue_budget: McpMemoryBudget) -> Self {
        Self {
            sessions: Arc::new(DashMap::new()),
            create_lock: Arc::new(parking_lot::Mutex::new(())),
            shutdown: CancellationToken::new(),
            queue_budget,
        }
    }

    /// 触发全量停机：取消所有会话的 forwarder 后台任务并清空活跃会话表。
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.sessions.clear();
    }

    /// 创建新会话,返回 `(session_id, 出站接收端)`。
    ///
    /// 内部 spawn forwarder task:单消费者从入站读、单生产者写出站,保证出站顺序与入站入队
    /// 顺序一致。出站接收端用于 SSE GET 循环读取事件。需在 tokio runtime 上下文调用。
    ///
    /// 返回 `None` 表示当前会话数已达 [`MAX_SSE_SESSIONS`] 上限,调用方应回 503。
    pub fn create(&self) -> Option<(String, mpsc::Receiver<SseEvent>)> {
        // 上限检查与 insert 必须原子:并发建连时 `len() >= MAX` 通过后另一个请求
        // 抢先 insert,此处再 insert 会突破上限(每个会话还各带一个 forwarder task)。
        let _guard = self.create_lock.lock();
        if self.sessions.len() >= MAX_SSE_SESSIONS {
            log::warn!("SSE 会话数已达上限 {MAX_SSE_SESSIONS},拒绝新建会话");
            return None;
        }
        let session_id = uuid::Uuid::new_v4().to_string();
        let (in_tx, mut in_rx) = mpsc::channel::<SseEvent>(256);
        let (out_tx, out_rx) = mpsc::channel::<SseEvent>(256);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let sessions = self.sessions.clone();
        let forwarder_id = session_id.clone();
        let shutdown = self.shutdown.clone();
        let forwarder = tokio::spawn(async move {
            // forwarder 每轮从注册表读取当前出站发送端:重连接管(take_out_rx
            // 换出出站通道)后事件立即流向新连接;注册表条目已删除或收到停机信号则结束。
            loop {
                let event = tokio::select! {
                    _ = shutdown.cancelled() => break,
                    maybe_ev = in_rx.recv() => match maybe_ev {
                        Some(ev) => ev,
                        None => break,
                    }
                };
                let Some((generation, out_tx)) = sessions
                    .get(&forwarder_id)
                    .map(|e| (e.value().generation, e.value().out_tx.clone()))
                else {
                    break; // 会话已清理
                };
                if out_tx.send(event.clone()).await.is_ok() {
                    continue;
                }
                // 出站接收端已关闭:可能恰逢重连接管(旧接收端随旧连接断开)。
                // 若代数已推进,把该事件改投到新出站通道重试一次;否则会话已死,退出。
                let Some((new_generation, new_out_tx)) = sessions
                    .get(&forwarder_id)
                    .map(|e| (e.value().generation, e.value().out_tx.clone()))
                else {
                    break;
                };
                if new_generation > generation && new_out_tx.send(event).await.is_ok() {
                    continue;
                }
                break;
            }
        });
        self.sessions.insert(
            session_id.clone(),
            SessionChannels {
                in_tx,
                out_tx,
                generation: 0,
                queued_bytes,
                forwarder,
            },
        );
        Some((session_id, out_rx))
    }

    /// 判断指定会话是否存在。
    pub fn contains(&self, session_id: &str) -> bool {
        self.sessions.contains_key(session_id)
    }

    /// 按 session_id 获取入站发送端。仅用于 crate 内测试与受控内部路径。
    #[cfg(test)]
    pub(crate) fn get(&self, session_id: &str) -> Option<mpsc::Sender<SseEvent>> {
        self.sessions
            .get(session_id)
            .map(|s| s.value().in_tx.clone())
    }

    /// 返回指定会话当前排队事件的字节数。
    pub fn queued_bytes(&self, session_id: &str) -> Option<usize> {
        self.sessions
            .get(session_id)
            .map(|session| session.value().queued_bytes.load(Ordering::Relaxed))
    }

    /// 返回所有 SSE 会话当前排队事件的总字节数。
    pub fn global_queued_bytes(&self) -> usize {
        self.queue_budget.used()
    }

    /// 向指定会话推送 `message` 事件:序列化 payload 为 JSON-RPC 文本并入站通道。
    ///
    /// 返回 `true` 表示已入队;`false` 表示通道积压满/已关闭/会话不存在,
    /// 事件被丢弃。不阻塞调用方,统一控制面/数据面/错误三处 SSE 推送的
    /// 错误处理策略。**调用方必须对 `false` 累计丢弃指标**——对 AI 工具网关
    /// 而言,丢弃的正是 tools/call 的调用结果,客户端收到 202 后永久等不到
    /// 响应,只能靠指标发现"慢读客户端导致响应丢失"。
    pub fn push_message<T: serde::Serialize>(&self, session_id: &str, payload: &T) -> bool {
        // 先查会话存在性再序列化:旧实现先 to_string 后 get,客户端断开后的每次
        // 推送(SSE 响应常态)都白费一次序列化开销。
        let Some((in_tx, session_bytes)) = self.sessions.get(session_id).map(|session| {
            (
                session.value().in_tx.clone(),
                session.value().queued_bytes.clone(),
            )
        }) else {
            return false;
        };
        // 序列化失败视作事件丢弃,返回 false 由调用方累计 MCP_SSE_DROPPED,而非
        // 发出空的 data: 帧(客户端收到非 JSON-RPC 畸形帧,协议错误)。
        let Ok(data) = serde_json::to_string(payload) else {
            return false;
        };
        let bytes = data.len();
        let mut queue_reservation = McpMemoryReservation::new(self.queue_budget.clone());
        if !queue_reservation.try_grow(bytes) {
            log::debug!("SSE 实例队列内存预算已满,会话 [{session_id}] 事件已丢弃");
            return false;
        }
        if !try_reserve_counter(&session_bytes, MAX_SSE_SESSION_QUEUE_BYTES, bytes) {
            log::debug!("SSE 会话 [{session_id}] 队列字节预算已满,事件已丢弃");
            return false;
        }

        let mut event = SseEvent::new_event(session_id, "message", data);
        event.budget = Some(Arc::new(SseBudgetLease {
            bytes,
            session_bytes,
            _queue_reservation: queue_reservation,
        }));
        if let Err(error) = in_tx.try_send(event) {
            match error {
                mpsc::error::TrySendError::Full(_) => {
                    // debug 而非 warn:积压期间每个事件都刷一条 warn 会日志风暴
                    log::debug!("SSE 会话 [{session_id}] 通道积压已满,事件已丢弃");
                }
                mpsc::error::TrySendError::Closed(_) => {
                    log::debug!("SSE 会话 [{session_id}] 通道已关闭,推送取消");
                }
            }
            return false;
        }
        true
    }

    /// 重连接管:若会话仍存在,换出新的出站接收端供重连的 SSE GET 读取,
    /// 并推进出站通道代数(旧连接的 RAII Guard 此后不得再删除本会话)。
    ///
    /// 返回 `(接收端, 新代数)`;会话不存在(从未创建或已断开清理)时返回
    /// `None`,调用方应回退按新建会话处理。
    pub fn take_out_rx(&self, session_id: &str) -> Option<(mpsc::Receiver<SseEvent>, u64)> {
        let mut entry = self.sessions.get_mut(session_id)?;
        let (out_tx, out_rx) = mpsc::channel::<SseEvent>(256);
        entry.value_mut().out_tx = out_tx;
        entry.value_mut().generation += 1;
        let generation = entry.value().generation;
        Some((out_rx, generation))
    }

    /// 按 (session_id, 代数) 移除会话:仅当代数与当前一致才真正删除
    /// (入站发送端随之关闭、forwarder 退出),返回是否真正删除。
    ///
    /// 被重连接管的会话(代数已推进)不在此删除——其生命周期由新连接接管,
    /// 旧连接断开时只应退出自身,不得清掉还在服务的会话。
    pub fn remove_if_generation(&self, session_id: &str, generation: u64) -> bool {
        // 原子「读 + 判 + 删」:旧实现先 get 读代数、再 remove,两步之间存在竞态
        // ——并发重连(take_out_rx 推进代数)恰好落在两步之间时,旧连接的 RAII
        // guard 会误删刚被新连接接管的会话,代数机制形同虚设。remove_if 在持锁
        // 内部完成谓词判断与删除,与 take_out_rx 的 get_mut 互斥,不再有窗口。
        self.sessions
            .remove_if(session_id, |_, v| v.generation == generation)
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_event_to_bytes_with_type() {
        let ev = SseEvent::new_event("s1", "endpoint", "/mcp-servers/petstore/sse?session_id=s1");
        assert_eq!(
            String::from_utf8(ev.to_bytes()).unwrap(),
            "event: endpoint\r\ndata: /mcp-servers/petstore/sse?session_id=s1\r\n\r\n"
        );
    }

    #[test]
    fn sse_event_to_bytes_without_type() {
        let ev = SseEvent::new("s1", "accepted");
        assert_eq!(
            String::from_utf8(ev.to_bytes()).unwrap(),
            "data: accepted\r\n\r\n"
        );
    }

    #[test]
    fn sse_event_to_bytes_multiline() {
        let ev = SseEvent::new("s1", "line1\nline2\r\nline3");
        assert_eq!(
            String::from_utf8(ev.to_bytes()).unwrap(),
            "data: line1\r\ndata: line2\r\ndata: line3\r\n\r\n"
        );
    }

    #[tokio::test]
    async fn registry_create_get_remove() {
        let reg = SessionRegistry::new();
        let (id, _rx) = reg.create().expect("create 应成功");
        assert!(reg.get(&id).is_some());
        assert!(reg.remove_if_generation(&id, 0));
        assert!(reg.get(&id).is_none());
    }

    #[tokio::test]
    async fn forwarder_preserves_push_order() {
        // 回归问题 8:per-session forwarder 单生产者写出站,事件顺序与入队顺序一致
        let reg = SessionRegistry::new();
        let (id, mut rx) = reg.create().expect("create 应成功");
        let tx = reg.get(&id).expect("会话应存在");
        for i in 0..5 {
            tx.try_send(SseEvent::new(&id, format!("msg-{i}")))
                .expect("try_send 应成功");
        }
        for i in 0..5 {
            let ev = rx.recv().await.expect("应收到事件");
            assert_eq!(ev.data, format!("msg-{i}"));
        }
        assert!(reg.remove_if_generation(&id, 0));
    }

    #[tokio::test]
    async fn push_message_accounts_and_releases_queue_bytes() {
        let reg = SessionRegistry::new();
        let (id, mut rx) = reg.create().expect("create 应成功");
        let payload = serde_json::json!({ "message": "有序响应" });
        let expected_bytes = serde_json::to_string(&payload)
            .expect("测试负载应可序列化")
            .len();

        assert!(reg.push_message(&id, &payload));
        assert_eq!(reg.queued_bytes(&id), Some(expected_bytes));

        let event = rx.recv().await.expect("应收到 SSE 事件");
        assert_eq!(reg.queued_bytes(&id), Some(expected_bytes));
        drop(event);
        assert_eq!(reg.queued_bytes(&id), Some(0));
    }

    #[tokio::test]
    async fn take_out_rx_swaps_outbound_channel() {
        // 回归:客户端断线重连(2024-11-05 SSE)携带原 session_id 时,
        // 应复用会话并接管其出站通道,而非新建会话
        let reg = SessionRegistry::new();
        let (id, mut rx1) = reg.create().expect("create 应成功");
        // 重连接管:换出新接收端并推进代数
        let (mut rx2, generation) = reg.take_out_rx(&id).expect("会话存在应可接管");
        assert_eq!(generation, 1);
        let tx = reg.get(&id).expect("会话应存在");
        tx.try_send(SseEvent::new(&id, "msg-after-reconnect"))
            .expect("try_send 应成功");
        // 事件流向新接收端,旧接收端不再收到(出站通道已被换出)
        let ev2 = rx2.recv().await.expect("新接收端应收到事件");
        assert_eq!(ev2.data, "msg-after-reconnect");
        assert!(rx1.try_recv().is_err());
        // 旧代数清理不生效(会话被接管),新代数清理生效
        assert!(!reg.remove_if_generation(&id, 0));
        assert!(reg.get(&id).is_some());
        assert!(reg.remove_if_generation(&id, 1));
        assert!(reg.get(&id).is_none());
        // 会话不存在时接管失败
        assert!(reg.take_out_rx(&id).is_none());
    }
}
