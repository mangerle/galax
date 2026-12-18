//! MCP SSE 会话管理:session_id 分配 + 事件广播通道。
//!
//! SSE 传输(2024-11-05)是有状态的:GET 建连时分配 session_id 并建立事件通道,
//! POST 发消息时按 session_id 关联到对应 SSE 流,响应经通道异步推送(设计文档 §10)。
//!
//! 会话存储为进程级内存 `DashMap`,首期不做分布式同步(设计文档 §10.3)。

use dashmap::DashMap;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Notify;

use crate::budget::{McpMemoryBudget, McpMemoryReservation};

/// 单个 SSE 会话队列字节上限（32MB）。
const MAX_SSE_SESSION_QUEUE_BYTES: usize = 32 * 1024 * 1024;
/// 单个 SSE 会话有界队列最大事件条数（防止高频小事件无限堆积）。
const MAX_SSE_SESSION_QUEUE_LEN: usize = 256;

/// SSE 事件:按 session_id 过滤,推送到对应 SSE 流。
///
/// 事件按值移动入队与消费，无需克隆；内存预算租约直接内联持有，省去每事件 `Arc` 分配。
#[derive(Debug)]
pub struct SseEvent {
    /// 目标会话 id。
    pub session_id: String,
    /// 事件类型(如 "endpoint"、"message"),为 `None` 时为默认事件。
    pub event: Option<&'static str>,
    /// 事件数据(JSON-RPC payload 或端点 URL 或注释文本)。
    pub data: String,
    /// 是否为注释帧 (以 `:` 开头,用于 SSE 心跳保活)。
    pub is_comment: bool,
    /// 队列字节预算租约；事件析构时自动归还至会话与实例预算。
    budget: Option<SseBudgetLease>,
}

#[derive(Debug)]
struct SseBudgetLease {
    _session_reservation: McpMemoryReservation,
    _queue_reservation: McpMemoryReservation,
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

    /// 序列化为 SSE 帧字节，支持多行 data（按 W3C SSE 规范每一行都需要 `data:` 前缀，保留末尾空行）。
    pub fn to_bytes(&self) -> Vec<u8> {
        let extra = self.event.map_or(0, |ty| 9 + ty.len()) + 16;
        let mut buf = Vec::with_capacity(self.data.len() + extra);
        if self.is_comment {
            if self.data.is_empty() {
                buf.extend_from_slice(b":\r\n\r\n");
            } else {
                for raw_line in self.data.split('\n') {
                    let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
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
            for raw_line in self.data.split('\n') {
                let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
                buf.extend_from_slice(b"data: ");
                buf.extend_from_slice(line.as_bytes());
                buf.extend_from_slice(b"\r\n");
            }
        }
        buf.extend_from_slice(b"\r\n");
        buf
    }
}

/// 会话注册表:session_id -> 单队列有界会话通道。
///
/// # 设计原理（Why）
/// 直接在每个会话上维护有界 `Mutex<VecDeque<SseEvent>> + Notify`，由 SSE GET 协程直接消费：
/// 1. 彻底消灭旧架构“每会话 1 个常驻 forwarder 协程 + 双 mpsc 通道”的万级协程与内存开销；
/// 2. 消除旧 forwarder 每条事件无条件 `event.clone()` 深拷贝整份 JSON-RPC 响应的性能陷阱；
/// 3. 重连接管（`take_out_rx`）只需推进 `generation` 并 `notify_waiters()`，旧接收端立即退出，
///    队列中未消费事件无缝由新连接继续按入队顺序读取，零事件丢失。
#[derive(Clone, Default)]
pub struct SessionRegistry {
    sessions: Arc<DashMap<String, Arc<SessionQueue>>>,
    /// 当前活跃会话数（无锁 CAS 预占/归还，消除粗粒度全局互斥锁与三层嵌套锁）
    active_count: Arc<AtomicUsize>,
    /// 当前网关实例共享的 SSE 队列内存预算。
    queue_budget: McpMemoryBudget,
}

struct SessionQueueState {
    queue: VecDeque<SseEvent>,
    generation: u64,
    closed: bool,
}

struct SessionQueue {
    /// 会话所属的 MCP 服务名（`None` 表示全局聚合端点），不可变，防止跨服务会话劫持与串流注入。
    service_name: Option<String>,
    state: Mutex<SessionQueueState>,
    notify: Notify,
    /// 当前会话独立字节预算（复用 `McpMemoryBudget`，消除重复 CAS 代码）。
    session_budget: McpMemoryBudget,
    /// 关闭状态的无锁快照，供投递前快速拒绝避免无谓序列化与预算预留。
    closed: AtomicBool,
    /// 队列长度的无锁快照，供投递前快速判断满队列（最终一致性校验仍在互斥锁内完成）。
    queued: AtomicUsize,
}

impl SessionQueue {
    fn new(service_name: Option<String>) -> Self {
        Self {
            service_name,
            state: Mutex::new(SessionQueueState {
                queue: VecDeque::new(),
                generation: 0,
                closed: false,
            }),
            notify: Notify::new(),
            session_budget: McpMemoryBudget::new(MAX_SSE_SESSION_QUEUE_BYTES),
            closed: AtomicBool::new(false),
            queued: AtomicUsize::new(0),
        }
    }

    fn matches_service(&self, expected: Option<&str>) -> bool {
        self.service_name.as_deref() == expected
    }

    /// 无锁预检查队列是否已关闭或已满，避免每次投递先获取互斥锁。
    fn is_closed_or_full(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            || self.queued.load(Ordering::Relaxed) >= MAX_SSE_SESSION_QUEUE_LEN
    }

    fn try_push(&self, event: SseEvent) -> Result<(), &'static str> {
        let mut state = self.state.lock();
        if state.closed {
            return Err("closed");
        }
        if state.queue.len() >= MAX_SSE_SESSION_QUEUE_LEN {
            return Err("full");
        }
        state.queue.push_back(event);
        self.queued.store(state.queue.len(), Ordering::Relaxed);
        drop(state);
        self.notify.notify_one();
        Ok(())
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.queue.clear();
        self.queued.store(0, Ordering::Relaxed);
        self.closed.store(true, Ordering::Release);
        drop(state);
        self.notify.notify_waiters();
    }
}

/// SSE 出站事件接收端（绑定到特定会话代数；重连接管或会话关闭时返回 `None`）。
pub struct SseReceiver {
    queue: Arc<SessionQueue>,
    generation: u64,
}

impl SseReceiver {
    /// 异步等待下一条 SSE 事件（取消安全，可用于 `tokio::select!`）。
    pub async fn recv(&mut self) -> Option<SseEvent> {
        loop {
            let notified = self.queue.notify.notified();
            {
                let mut state = self.queue.state.lock();
                if state.closed || state.generation != self.generation {
                    return None;
                }
                if let Some(ev) = state.queue.pop_front() {
                    self.queue
                        .queued
                        .store(state.queue.len(), Ordering::Relaxed);
                    return Some(ev);
                }
            }
            notified.await;
        }
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Result<SseEvent, ()> {
        let mut state = self.queue.state.lock();
        if state.closed || state.generation != self.generation {
            return Err(());
        }
        let event = state.queue.pop_front().ok_or(())?;
        self.queue
            .queued
            .store(state.queue.len(), Ordering::Relaxed);
        Ok(event)
    }
}

/// SSE 会话数上限:防恶意建连制造内存泄漏型 DoS(设计文档 §10.3)。
pub const MAX_SSE_SESSIONS: usize = 10000;

impl SessionRegistry {
    pub fn new() -> Self {
        Self::with_queue_budget(McpMemoryBudget::new(64 * 1024 * 1024))
    }

    /// 使用网关实例级内存预算创建会话注册表。
    pub fn with_queue_budget(queue_budget: McpMemoryBudget) -> Self {
        Self {
            sessions: Arc::new(DashMap::new()),
            active_count: Arc::new(AtomicUsize::new(0)),
            queue_budget,
        }
    }

    /// 触发全量停机：关闭所有活跃会话队列以唤醒等待中的 SSE 连接优雅退出。
    ///
    /// 注意：此处不直接 `clear()` 注册表，而是交由被唤醒连接的 `SseSessionGuard::drop`
    /// 调用 `remove_if_generation` 自然移除并同步递减 `active_count` 与 Prometheus 活跃会话指标，
    /// 避免停机后活跃会话指标永久漂移。
    pub fn shutdown(&self) {
        let queues: Vec<Arc<SessionQueue>> =
            self.sessions.iter().map(|e| e.value().clone()).collect();
        for queue in queues {
            queue.close();
        }
    }

    /// 创建绑定到指定 MCP 服务（或聚合端点 `None`）的新会话，返回 `(session_id, 出站接收端)`。
    ///
    /// 返回 `None` 表示当前会话数已达 [`MAX_SSE_SESSIONS`] 上限，调用方应回 503。
    pub fn create(&self, service_name: Option<String>) -> Option<(String, SseReceiver)> {
        let mut current = self.active_count.load(Ordering::Acquire);
        loop {
            if current >= MAX_SSE_SESSIONS {
                log::warn!("SSE 会话数已达上限 {MAX_SSE_SESSIONS},拒绝新建会话");
                return None;
            }
            match self.active_count.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        let session_id = uuid::Uuid::new_v4().to_string();
        let queue = Arc::new(SessionQueue::new(service_name));
        self.sessions.insert(session_id.clone(), queue.clone());
        Some((
            session_id,
            SseReceiver {
                queue,
                generation: 0,
            },
        ))
    }

    /// 判断指定会话是否存在、未关闭且归属于指定服务（`None` 表示聚合端点）。
    pub fn contains_for_service(&self, session_id: &str, service_name: Option<&str>) -> bool {
        self.sessions.get(session_id).is_some_and(|entry| {
            let queue = entry.value();
            queue.matches_service(service_name) && !queue.closed.load(Ordering::Acquire)
        })
    }

    /// 判断指定会话是否存在。
    pub fn contains(&self, session_id: &str) -> bool {
        self.sessions.contains_key(session_id)
    }

    /// 测试专用：向指定会话直接推入事件。
    #[cfg(test)]
    pub(crate) fn push_raw_for_test(&self, session_id: &str, event: SseEvent) -> bool {
        self.sessions
            .get(session_id)
            .map(|entry| entry.value().try_push(event).is_ok())
            .unwrap_or(false)
    }

    /// 返回指定会话当前排队事件的字节数。
    pub fn queued_bytes(&self, session_id: &str) -> Option<usize> {
        self.sessions
            .get(session_id)
            .map(|session| session.value().session_budget.used())
    }

    /// 返回所有 SSE 会话当前排队事件的总字节数。
    pub fn global_queued_bytes(&self) -> usize {
        self.queue_budget.used()
    }

    /// 向指定会话推送 `message` 事件:先检查队列状态，再序列化 payload 并入队。
    pub fn push_message<T: serde::Serialize>(&self, session_id: &str, payload: &T) -> bool {
        let Some(queue) = self.sessions.get(session_id).map(|s| s.value().clone()) else {
            return false;
        };
        if queue.is_closed_or_full() {
            log::debug!("SSE 会话 [{session_id}] 队列已满或已关闭，跳过序列化直接丢弃");
            return false;
        }
        let Ok(data) = serde_json::to_string(payload) else {
            return false;
        };
        let bytes = data.len();
        let mut queue_reservation = McpMemoryReservation::new(self.queue_budget.clone());
        if !queue_reservation.try_grow(bytes) {
            log::debug!("SSE 实例队列内存预算已满,会话 [{session_id}] 事件已丢弃");
            return false;
        }
        let mut session_reservation = McpMemoryReservation::new(queue.session_budget.clone());
        if !session_reservation.try_grow(bytes) {
            log::debug!("SSE 会话 [{session_id}] 队列字节预算已满,事件已丢弃");
            return false;
        }

        let mut event = SseEvent::new_event(session_id, "message", data);
        event.budget = Some(SseBudgetLease {
            _session_reservation: session_reservation,
            _queue_reservation: queue_reservation,
        });
        if let Err(reason) = queue.try_push(event) {
            log::debug!("SSE 会话 [{session_id}] 入队失败({reason}),事件已丢弃");
            return false;
        }
        true
    }

    /// 重连接管:若会话仍存在且归属服务一致,推进代数唤醒旧接收端退出,并返回新的出站接收端。
    pub fn take_out_rx(
        &self,
        session_id: &str,
        service_name: Option<&str>,
    ) -> Option<(SseReceiver, u64)> {
        let queue = self.sessions.get(session_id).map(|e| e.value().clone())?;
        if !queue.matches_service(service_name) {
            return None;
        }
        let generation = {
            let mut state = queue.state.lock();
            if state.closed {
                return None;
            }
            state.generation += 1;
            state.generation
        };
        queue.notify.notify_waiters();
        Some((SseReceiver { queue, generation }, generation))
    }

    /// 按 (session_id, 代数) 移除会话:仅当代数与当前一致才真正删除。
    pub fn remove_if_generation(&self, session_id: &str, generation: u64) -> bool {
        let removed = self.sessions.remove_if(session_id, |_, queue| {
            queue.state.lock().generation == generation
        });
        if let Some((_, queue)) = removed {
            self.active_count.fetch_sub(1, Ordering::AcqRel);
            queue.close();
            true
        } else {
            false
        }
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

    #[test]
    fn sse_event_to_bytes_preserves_trailing_empty_line() {
        let ev = SseEvent::new("s1", "line1\n");
        assert_eq!(
            String::from_utf8(ev.to_bytes()).unwrap(),
            "data: line1\r\ndata: \r\n\r\n"
        );
    }

    #[tokio::test]
    async fn registry_create_get_remove() {
        let reg = SessionRegistry::new();
        let (id, _rx) = reg
            .create(Some("svc-a".to_string()))
            .expect("create 应成功");
        assert!(reg.contains(&id));
        assert!(reg.contains_for_service(&id, Some("svc-a")));
        assert!(!reg.contains_for_service(&id, Some("svc-b")));
        assert!(!reg.contains_for_service(&id, None));
        assert!(reg.remove_if_generation(&id, 0));
        assert!(!reg.contains(&id));
    }

    #[tokio::test]
    async fn forwarder_preserves_push_order() {
        let reg = SessionRegistry::new();
        let (id, mut rx) = reg.create(None).expect("create 应成功");
        for i in 0..5 {
            assert!(reg.push_raw_for_test(&id, SseEvent::new(&id, format!("msg-{i}"))));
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
        let (id, mut rx) = reg.create(None).expect("create 应成功");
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
    async fn take_out_rx_swaps_outbound_channel_and_blocks_cross_service_hijack() {
        // 回归:客户端断线重连(2024-11-05 SSE)携带原 session_id 时,
        // 仅同服务归属允许接管,跨服务劫持必须拒绝
        let reg = SessionRegistry::new();
        let (id, mut rx1) = reg
            .create(Some("petstore".to_string()))
            .expect("create 应成功");
        assert!(
            reg.take_out_rx(&id, Some("other-svc")).is_none(),
            "跨服务重连接管必须被拒绝"
        );
        assert!(
            reg.take_out_rx(&id, None).is_none(),
            "聚合端点不得接管单服务会话"
        );
        // 重连接管:换出新接收端并推进代数
        let (mut rx2, generation) = reg
            .take_out_rx(&id, Some("petstore"))
            .expect("同服务会话存在应可接管");
        assert_eq!(generation, 1);
        assert!(reg.push_raw_for_test(&id, SseEvent::new(&id, "msg-after-reconnect")));
        // 事件流向新接收端,旧接收端不再收到(代数已推进)
        let ev2 = rx2.recv().await.expect("新接收端应收到事件");
        assert_eq!(ev2.data, "msg-after-reconnect");
        assert!(rx1.try_recv().is_err());
        // 旧代数清理不生效(会话被接管),新代数清理生效
        assert!(!reg.remove_if_generation(&id, 0));
        assert!(reg.contains(&id));
        assert!(reg.remove_if_generation(&id, 1));
        assert!(!reg.contains(&id));
        // 会话不存在时接管失败
        assert!(reg.take_out_rx(&id, Some("petstore")).is_none());
    }

    #[tokio::test]
    async fn shutdown_wakes_receiver_and_preserves_entry_for_guard_cleanup() {
        let reg = SessionRegistry::new();
        let (id, mut rx) = reg
            .create(Some("svc-a".to_string()))
            .expect("create 应成功");
        reg.shutdown();
        assert!(rx.recv().await.is_none(), "shutdown 必须唤醒并终止接收端");
        assert!(
            !reg.contains_for_service(&id, Some("svc-a")),
            "关闭后的会话不得继续接受 POST"
        );
        assert!(
            reg.remove_if_generation(&id, 0),
            "shutdown 后 SseSessionGuard::drop 必须仍能命中并递减计数"
        );
        assert_eq!(reg.active_count.load(Ordering::Acquire), 0);
    }
}
