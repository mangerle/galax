//! MCP 数据面处理模块:tools/call 请求与响应的双向 Transformer。

use galax_mcp::{McpCtx, ResponseBuilder};

pub struct McpDataPlane;

impl McpDataPlane {
    /// 上游响应结束(end_of_stream)时,将累积的上游 Body 转为 CallToolResult 的 JSON-RPC 响应。
    pub fn build_upstream_response(
        state: &McpCtx,
        status: u16,
        limit: usize,
    ) -> galax_mcp::JsonRpcResponse {
        let tool_result = ResponseBuilder::build_call_tool_result(
            status,
            &state.upstream_body,
            state.upstream_content_type.as_deref(),
            state.body_truncated,
            limit,
        );

        let result_value = serde_json::to_value(&tool_result).unwrap_or_default();
        galax_mcp::JsonRpcResponse::new(state.request_id.clone(), result_value)
    }
}
