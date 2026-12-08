//! MCP(Model Context Protocol) 模块网关运行时适配层。
//!
//! 包含控制面短路处理、数据面 tools/call 双向转换与 SSE 长连接会话管理。

pub mod control;
pub mod data;
pub mod session;

use crate::GatewayCtx;
use bytes::Bytes;
pub use galax_mcp::{McpCtx, TransportMode};
use pingora::Result;
use pingora::proxy::Session;
pub use session::SseSessionGuard;

/// 从 `GatewayCtx.protocol_states` 中提取/下转 `McpCtx` 的辅助函数。
pub fn get_mcp_state(ctx: &mut GatewayCtx) -> Option<&mut McpCtx> {
    ctx.get_state_mut::<McpCtx>()
}

/// MCP 统一代理适配器。
pub struct McpProtocolAdapter;

impl McpProtocolAdapter {
    /// 判断当前 `GatewayCtx` 是否包含生效的 MCP 状态。
    pub fn is_mcp(ctx: &GatewayCtx) -> bool {
        ctx.has_state::<McpCtx>()
    }

    /// 执行 MCP 请求的分流、控制面短路与数据面改写。
    pub async fn handle_mcp_request(
        gateway: &crate::Gateway,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> Result<bool> {
        control::McpControlPlane::handle_mcp_request(gateway, session, ctx).await
    }

    /// 上游请求头过滤/清洗处理 (§3.8)。
    pub fn handle_upstream_request_filter(
        state: &McpCtx,
        upstream_request: &mut pingora::http::RequestHeader,
    ) {
        data::McpDataPlane::handle_upstream_request_filter(state, upstream_request);
    }

    /// 请求体替换机制 (§3.23)。
    pub fn handle_request_body_filter(state: &mut McpCtx, body: &mut Option<Bytes>) {
        data::McpDataPlane::handle_request_body_filter(state, body);
    }

    /// 响应头清洗与状态码改写处理 (§3.8)。
    pub fn handle_response_filter(
        state: &McpCtx,
        response_header: &mut pingora::http::ResponseHeader,
    ) {
        data::McpDataPlane::handle_response_filter(state, response_header);
    }

    /// 响应体缓冲累积与双侧上限截断处理 (§3.12)。
    pub fn handle_response_body_filter(state: &mut McpCtx, body: &Option<Bytes>, limit: usize) {
        data::McpDataPlane::handle_response_body_filter(state, body, limit);
    }
}
