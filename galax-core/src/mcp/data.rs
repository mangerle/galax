//! MCP 数据面处理模块:tools/call 请求与响应的双向 Transformer。

use bytes::Bytes;
use galax_mcp::{McpCtx, ResponseBuilder, TransportMode};

pub struct McpDataPlane;

impl McpDataPlane {
    /// 上游请求头过滤/清洗处理 (§3.8)。
    pub fn handle_upstream_request_filter(
        state: &McpCtx,
        upstream_request: &mut pingora::http::RequestHeader,
    ) {
        if let Some(headers) = &state.rewritten_headers {
            for (k, v) in headers {
                let _ = upstream_request.insert_header(k.clone(), v.clone());
            }
        }
        if let Some(len) = state.new_body_len {
            let _ = upstream_request.insert_header("Content-Length", len.to_string());
            let _ = upstream_request.remove_header("Transfer-Encoding");
        }
    }

    /// 请求体替换机制 (§3.23)。
    pub fn handle_request_body_filter(state: &mut McpCtx, body: &mut Option<Bytes>) {
        if let Some(rewritten) = state.rewritten_body.take() {
            *body = Some(rewritten);
        } else {
            *body = None;
        }
    }

    /// 响应头清洗与状态码改写处理 (§3.8)。
    pub fn handle_response_filter(
        state: &McpCtx,
        response_header: &mut pingora::http::ResponseHeader,
    ) {
        if state.is_notification {
            // 通知类请求(无 id):JSON-RPC 规范规定服务端不得回任何响应。
            // assemble_mcp_response 已清空 body,这里把状态改写为 202 Accepted
            // 而非 200 + application/json——客户端收到"200 空 JSON"会当作
            // 正常响应,与规范语义不符。
            let _ = response_header.set_status(202);
            // 显式 Content-Length: 0 自定帧:只移除 CL 又不加任何传输帧时,空 body
            // 响应被 H1 层判为 close-delimited——POST 连接每处理一条通知就关闭、
            // 不复用(部分严格客户端还会挂起等 EOF)。
            let _ = response_header.remove_header("Content-Length");
            let _ = response_header.insert_header("Content-Length", "0");
            return;
        }
        if state.transport_mode == TransportMode::Sse {
            let _ = response_header.set_status(202);
        } else {
            let _ = response_header.set_status(200);
            let _ = response_header.insert_header("Content-Type", "application/json");
        }
        let _ = response_header.remove_header("Content-Length");
        let _ = response_header.insert_header("Transfer-Encoding", "chunked");
    }

    /// 响应体缓冲累积与双侧上限截断处理 (§3.12)。
    pub fn handle_response_body_filter(state: &mut McpCtx, body: &Option<Bytes>, limit: usize) {
        if let Some(chunk) = body
            && !state.body_truncated
        {
            if state.upstream_body.len().saturating_add(chunk.len()) > limit {
                state.body_truncated = true;
                // 触发截断后立即释放已缓冲的堆内存，后续不会再用于响应改写
                state.upstream_body = Vec::new();
                state.clear_response_reservation();
                log::warn!("MCP 上游响应体已超过 Limit ({} 字节),触发截断", limit);
            } else if !state.try_reserve_response_bytes(chunk.len()) {
                state.body_truncated = true;
                state.upstream_body = Vec::new();
                state.clear_response_reservation();
                log::warn!("MCP 上游响应体累计缓冲触及全局内存预算，服务端触发截断以保护进程内存");
            } else {
                state.upstream_body.extend_from_slice(chunk);
            }
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handle_response_filter_streamable_with_session_id_keeps_200() {
        let mut state = McpCtx::default();
        state.session_id = Some("session-123".to_string());
        state.transport_mode = TransportMode::Streamable;
        let mut header = pingora::http::ResponseHeader::build(200, Some(10)).unwrap();
        McpDataPlane::handle_response_filter(&state, &mut header);
        assert_eq!(header.status, 200);
    }

    #[test]
    fn test_handle_response_body_filter_truncates_and_frees_buffer() {
        let mut state = McpCtx::default();
        McpDataPlane::handle_response_body_filter(
            &mut state,
            &Some(Bytes::from_static(b"12345")),
            8,
        );
        assert!(!state.body_truncated);
        assert_eq!(state.upstream_body.len(), 5);

        // 追加后超出 limit=8：应置位 truncated 并释放已缓冲堆内存
        McpDataPlane::handle_response_body_filter(
            &mut state,
            &Some(Bytes::from_static(b"6789")),
            8,
        );
        assert!(state.body_truncated);
        assert!(state.upstream_body.is_empty());
        assert_eq!(state.upstream_body.capacity(), 0);
        assert_eq!(state.response_reserved_bytes(), 0);
    }

    #[test]
    fn test_handle_response_filter_sse_sets_202() {
        let mut state = McpCtx::default();
        state.session_id = Some("session-123".to_string());
        state.transport_mode = TransportMode::Sse;
        let mut header = pingora::http::ResponseHeader::build(200, Some(10)).unwrap();
        McpDataPlane::handle_response_filter(&state, &mut header);
        assert_eq!(header.status, 202);
    }
}
