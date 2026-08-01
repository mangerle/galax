//! MCP SSE 会话生命周期与物理清理 Guard (RAII 模式)。

use std::sync::Arc;

/// SSE 会话清理 Guard (RAII 模式)。
///
/// 当 SSE HTTP 代理连接断开(或连接任务被 cancel/Drop)时,
/// `Drop` 方法自动将 `session_id` 从 [`SessionRegistry`] 移除,
/// 递减 [`crate::metrics::MCP_ACTIVE_SESSIONS`] 指标,防止内存与并发会话泄漏。
pub struct SseSessionGuard {
    session_registry: Arc<galax_mcp::SessionRegistry>,
    session_id: String,
}

impl SseSessionGuard {
    pub fn new(session_registry: Arc<galax_mcp::SessionRegistry>, session_id: String) -> Self {
        crate::metrics::MCP_ACTIVE_SESSIONS
            .with_label_values(&["sse"])
            .inc();
        Self {
            session_registry,
            session_id,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

impl Drop for SseSessionGuard {
    fn drop(&mut self) {
        self.session_registry.remove(&self.session_id);
        crate::metrics::MCP_ACTIVE_SESSIONS
            .with_label_values(&["sse"])
            .dec();
        // debug 而非 info:高并发 SSE 场景下每会话断连一条 info 会刷屏
        log::debug!(
            "SSE 会话 [id={}] 已通过 RAII 机制自动销毁并释放资源",
            self.session_id
        );
    }
}
