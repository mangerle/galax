//! MCP SSE 会话生命周期与物理清理 Guard (RAII 模式)。

use std::sync::Arc;

use crate::metrics::GatewayMetrics;

/// SSE 会话清理 Guard (RAII 模式)。
///
/// 当 SSE HTTP 代理连接断开(或连接任务被 cancel/Drop)时,
/// `Drop` 方法按 (session_id, 代数) 尝试从 [`SessionRegistry`] 移除会话,
/// 成功时递减当前网关实例的 SSE 活跃会话指标,防止内存与并发会话泄漏。
pub struct SseSessionGuard {
    session_registry: Arc<galax_mcp::SessionRegistry>,
    metrics: Arc<GatewayMetrics>,
    session_id: String,
    /// 会话出站通道代数:创建时 0,被重连客户端接管时递增(take_out_rx)。
    /// Drop 时仅当代数未变才真正删除会话——旧连接(已断)的清理
    /// 不得误删已被新连接接管的会话。
    generation: u64,
}

impl SseSessionGuard {
    /// `generation` 为会话出站通道代数(create 为 0,`take_out_rx` 返回新代数);
    /// `reused` 标记是否为重连接管既有会话:复用连接不重复计入活跃会话指标
    /// (同一会话断线重连不应被计为两个活跃会话)。
    pub fn new(
        session_registry: Arc<galax_mcp::SessionRegistry>,
        session_id: String,
        generation: u64,
        reused: bool,
        metrics: Arc<GatewayMetrics>,
    ) -> Self {
        if !reused {
            metrics
                .mcp_active_sessions
                .with_label_values(&["sse"])
                .inc();
        }
        Self {
            session_registry,
            metrics,
            session_id,
            generation,
        }
    }
}

impl Drop for SseSessionGuard {
    fn drop(&mut self) {
        // 仅代数匹配才真正删除(被重连接管的会话由新连接接管生命周期);
        // 且仅在实际删除时递减指标,与 new 的「非复用才递增」对称,
        // 复用场景下活跃会话计数不漂移。
        if self
            .session_registry
            .remove_if_generation(&self.session_id, self.generation)
        {
            self.metrics
                .mcp_active_sessions
                .with_label_values(&["sse"])
                .dec();
        }
        // debug 而非 info:高并发 SSE 场景下每会话断连一条 info 会刷屏
        log::debug!(
            "SSE 会话 [id={}] 已通过 RAII 机制自动销毁并释放资源",
            self.session_id
        );
    }
}
