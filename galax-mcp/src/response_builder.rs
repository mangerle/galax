//! 上游 HTTP 响应到 JSON-RPC tools/call 结果的转换器。
//!
//! 详见设计文档 §9。上游 HTTP 响应体作为 `TextContent` 返回;HTTP 非 2xx 时
//! 标记 `isError=true`(工具执行错误,而非协议错误),供 LLM 自我纠错。

use crate::jsonrpc::{JsonRpcResponse, RequestId};
use serde_json::json;

/// 上游 HTTP 响应到 tools/call 结果的转换器。
pub struct ResponseBuilder;

impl ResponseBuilder {
    /// 将上游响应体转为 tools/call 的 JSON-RPC 成功响应。
    ///
    /// - 响应体优先根据 Content-Type 识别是否为文本格式。若无则以降级 UTF-8 校验决定。
    /// - `status` 非 2xx 时 `isError` 置 true(工具调用失败但仍作为正常结果返回)。
    pub fn build_tool_call_response(
        id: Option<RequestId>,
        status: u16,
        body: &[u8],
        content_type: Option<&str>,
    ) -> JsonRpcResponse {
        let is_error = !(200..300).contains(&status);

        let is_binary = if let Some(ct) = content_type {
            let ct_lower = ct.to_lowercase();
            !(ct_lower.contains("text/")
                || ct_lower.contains("json")
                || ct_lower.contains("xml")
                || ct_lower.contains("yaml")
                || ct_lower.contains("javascript")
                || ct_lower.contains("html"))
        } else {
            std::str::from_utf8(body).is_err()
        };

        let text = if is_binary {
            use base64::Engine;
            let b64 = base64::engine::general_purpose::STANDARD.encode(body);
            format!("[Binary Data (Base64)]: {b64}")
        } else {
            String::from_utf8_lossy(body).into_owned()
        };

        JsonRpcResponse::new(
            id,
            json!({
                "content": [{ "type": "text", "text": text }],
                "isError": is_error,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_tool_call_response_text() {
        let resp = ResponseBuilder::build_tool_call_response(
            None,
            200,
            b"hello world",
            Some("text/plain"),
        );
        assert_eq!(resp.result["content"][0]["text"], "hello world");
        assert_eq!(resp.result["isError"], false);
    }

    #[test]
    fn test_build_tool_call_response_json() {
        let resp = ResponseBuilder::build_tool_call_response(
            None,
            200,
            b"{\"status\":\"ok\"}",
            Some("application/json"),
        );
        assert_eq!(resp.result["content"][0]["text"], "{\"status\":\"ok\"}");
    }

    #[test]
    fn test_build_tool_call_response_binary() {
        let resp =
            ResponseBuilder::build_tool_call_response(None, 200, &[0, 1, 2, 3], Some("image/png"));
        assert!(
            resp.result["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("[Binary Data (Base64)]:")
        );
    }

    #[test]
    fn test_build_tool_call_response_fallback_utf8() {
        // 无 Content-Type，且是合法的 utf-8 -> 判定为 text
        let resp = ResponseBuilder::build_tool_call_response(None, 200, b"hello", None);
        assert_eq!(resp.result["content"][0]["text"], "hello");

        // 无 Content-Type，非法的 utf-8 -> 判定为 binary Base64
        let resp2 = ResponseBuilder::build_tool_call_response(None, 200, &[0xff, 0xff], None);
        assert!(
            resp2.result["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("[Binary Data (Base64)]:")
        );
    }
}
