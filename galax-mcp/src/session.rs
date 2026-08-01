//! MCP SSE 会话管理:session_id 分配 + 事件广播通道。
//!
//! SSE 传输(2024-11-05)是有状态的:GET 建连时分配 session_id 并建立事件通道,
//! POST 发消息时按 session_id 关联到对应 SSE 流,响应经通道异步推送(设计文档 §10)。
//!
//! 会话存储为进程级内存 `DashMap`,首期不做分布式同步(设计文档 §10.3)。

use dashmap::DashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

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
        }
    }

    /// 构造默认事件(无 `event` 字段)。
    pub fn new(session_id: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            event: None,
            data: data.into(),
            is_comment: false,
        }
    }

    /// 构造注释帧 (如 `: ping\r\n\r\n`),用于 SSE 连接保活。
    pub fn new_comment(session_id: impl Into<String>, comment: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            event: None,
            data: comment.into(),
            is_comment: true,
        }
    }

    /// 序列化为 SSE 帧字节，支持多行 data（按 W3C SSE 规范每一行都需要有 `data:` 前缀）。
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        if self.is_comment {
            if self.data.is_empty() {
                buf.extend_from_slice(b":\r\n\r\n");
            } else {
                for line in self.data.lines() {
                    buf.extend_from_slice(format!(": {line}\r\n").as_bytes());
                }
                buf.extend_from_slice(b"\r\n");
            }
            return buf;
        }
        if let Some(ty) = self.event {
            buf.extend_from_slice(format!("event: {ty}\r\n").as_bytes());
        }
        if self.data.is_empty() {
            buf.extend_from_slice(b"data: \r\n");
        } else {
            for line in self.data.lines() {
                buf.extend_from_slice(format!("data: {line}\r\n").as_bytes());
            }
        }
        buf.extend_from_slice(b"\r\n");
        buf
    }
}

/// 会话注册表:session_id -> 入站事件通道发送端。
///
/// GET 建连时 [`create`](Self::create) 分配 session_id,内部 spawn 一个 forwarder task,
/// 将入站通道(POST/响应推送 `try_send` 入队)的事件按入队顺序转发到出站通道(SSE GET 读取)。
/// forwarder 作为出站的唯一生产者,保证 SSE 流上事件顺序与推送入队顺序一致,避免同一会话
/// 多个并发 POST 各自 `tokio::spawn` 推送 task 导致的乱序(设计文档 §10)。
///
/// 通道采用 `tokio::sync::mpsc`:入站多生产者 `try_send`(同步入队,背压满时返回错误告警),
/// forwarder 单消费者 `send` 到出站(背压等待,不丢帧)。MCP 响应低频,入站容量 256 足以避免积压。
#[derive(Clone, Default)]
pub struct SessionRegistry {
    sessions: Arc<DashMap<String, mpsc::Sender<SseEvent>>>,
    /// 会话创建互斥:上限检查与插入原子化(check-then-act),
    /// 消除并发建连时 `len() >= MAX` 检查与 `insert` 之间的窗口。
    create_lock: Arc<parking_lot::Mutex<()>>,
}

/// SSE 会话数上限:防恶意建连制造内存/task 泄漏型 DoS(设计文档 §10.3)。
/// 导出供 galax-core 复用(503 文案与告警日志不得另写死一份)。
pub const MAX_SSE_SESSIONS: usize = 10000;

impl SessionRegistry {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(DashMap::new()),
            create_lock: Arc::new(parking_lot::Mutex::new(())),
        }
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
        tokio::spawn(async move {
            while let Some(event) = in_rx.recv().await {
                if out_tx.send(event).await.is_err() {
                    break; // 出站关闭(SSE GET 断开),forwarder 退出
                }
            }
        });
        self.sessions.insert(session_id.clone(), in_tx);
        Some((session_id, out_rx))
    }

    /// 按 session_id 获取入站发送端(POST/响应推送 `try_send` 入队用)。克隆发送端。
    pub fn get(&self, session_id: &str) -> Option<mpsc::Sender<SseEvent>> {
        self.sessions.get(session_id).map(|s| s.value().clone())
    }

    /// 向指定会话推送 `message` 事件:序列化 payload 为 JSON-RPC 文本并入站通道。
    ///
    /// 返回 `true` 表示已入队;`false` 表示通道积压满/已关闭/会话不存在,
    /// 事件被丢弃。不阻塞调用方,统一控制面/数据面/错误三处 SSE 推送的
    /// 错误处理策略。**调用方必须对 `false` 累计丢弃指标**——对 AI 工具网关
    /// 而言,丢弃的正是 tools/call 的调用结果,客户端收到 202 后永久等不到
    /// 响应,只能靠指标发现"慢读客户端导致响应丢失"。
    pub fn push_message<T: serde::Serialize>(&self, session_id: &str, payload: &T) -> bool {
        let data = serde_json::to_string(payload).unwrap_or_default();
        let event = SseEvent::new_event(session_id, "message", data);
        if let Some(tx) = self.sessions.get(session_id) {
            if let Err(e) = tx.try_send(event) {
                match e {
                    tokio::sync::mpsc::error::TrySendError::Full(_) => {
                        // debug 而非 warn:积压期间每个事件都刷一条 warn 会日志风暴
                        log::debug!("SSE 会话 [{session_id}] 通道积压已满,事件已丢弃");
                    }
                    tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                        log::debug!("SSE 会话 [{session_id}] 通道已关闭,推送取消");
                    }
                }
                return false;
            }
            true
        } else {
            false
        }
    }

    /// 移除会话(SSE 连接断开时调用,使入站发送端关闭、forwarder 退出)。
    pub fn remove(&self, session_id: &str) {
        self.sessions.remove(session_id);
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
        reg.remove(&id);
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
        reg.remove(&id);
    }
}
