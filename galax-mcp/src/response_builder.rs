//! 上游 HTTP 响应到 `rmcp::model::CallToolResult` 结果的转换器。
//!
//! 详见设计文档 §4.2。上游 HTTP 响应体作为 `ContentBlock` 返回;HTTP 非 2xx 时
//! 标记 `is_error = Some(true)`(工具执行错误,而非协议错误),供 LLM 自我纠错。
//! 支持图片格式原生生成 `ContentBlock::Image`。

use base64::Engine;
use rmcp::model::{CallToolResult, ContentBlock};

/// 上游 HTTP 响应到 `CallToolResult` 结果的转换器。
pub struct ResponseBuilder;

impl ResponseBuilder {
    /// 将上游响应体转为 `rmcp::model::CallToolResult` 结果。
    ///
    /// - 响应体优先根据 Content-Type 识别图片/文本/其他二进制。
    /// - `status` 非 200..=299 时 `is_error` 置 Some(true)(工具调用失败但仍作为正常结果返回)。
    /// - 若 `body_truncated` 为 true,替换为带截断警告的错误结果。
    pub fn build_call_tool_result(
        status: u16,
        body: &[u8],
        content_type: Option<&str>,
        body_truncated: bool,
        limit: usize,
    ) -> CallToolResult {
        let is_error = !(200..300).contains(&status);

        if body_truncated {
            return CallToolResult::error(vec![ContentBlock::text(format!(
                "[上游响应超过缓冲上限 ({limit} 字节), 已截断]"
            ))]);
        }

        let ct_lower = content_type.unwrap_or("").to_lowercase();
        if !ct_lower.starts_with("image/")
            && ct_lower.contains("json")
            && let Ok(json_value) = serde_json::from_slice::<serde_json::Value>(body)
        {
            return if is_error {
                CallToolResult::structured_error(json_value)
            } else {
                CallToolResult::structured(json_value)
            };
        }

        let block = if ct_lower.starts_with("image/") {
            // SVG 是文本/XML 而非栅格位图:走文本分支,让 LLM 直接读 XML。
            // 旧实现落入下方 "image/png" 兜底,base64 标错 MIME,LLM 拿到无法
            // 渲染的损坏图片(图表类 API 常见返回 image/svg+xml)。
            if ct_lower.contains("svg") {
                let text = String::from_utf8_lossy(body).into_owned();
                ContentBlock::text(text)
            } else {
                let mime = if ct_lower.contains("png") {
                    "image/png"
                } else if ct_lower.contains("jpeg") || ct_lower.contains("jpg") {
                    "image/jpeg"
                } else if ct_lower.contains("gif") {
                    "image/gif"
                } else if ct_lower.contains("webp") {
                    "image/webp"
                } else {
                    "image/png"
                };
                let b64 = base64::engine::general_purpose::STANDARD.encode(body);
                ContentBlock::image(b64, mime)
            }
        } else {
            let is_text = if !ct_lower.is_empty() {
                ct_lower.contains("text/")
                    || ct_lower.contains("json")
                    || ct_lower.contains("xml")
                    || ct_lower.contains("yaml")
                    || ct_lower.contains("javascript")
                    || ct_lower.contains("html")
            } else {
                std::str::from_utf8(body).is_ok()
            };

            if is_text {
                let text = String::from_utf8_lossy(body).into_owned();
                ContentBlock::text(text)
            } else {
                let b64 = base64::engine::general_purpose::STANDARD.encode(body);
                ContentBlock::text(format!("[Binary Data (Base64)]: {b64}"))
            }
        };

        if is_error {
            CallToolResult::error(vec![block])
        } else {
            CallToolResult::success(vec![block])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_tool_call_response_text() {
        let res = ResponseBuilder::build_call_tool_result(
            200,
            b"hello world",
            Some("text/plain"),
            false,
            16777216,
        );
        assert_eq!(res.is_error, Some(false));
        assert_eq!(res.content.len(), 1);
    }

    #[test]
    fn test_build_tool_call_response_image() {
        let res = ResponseBuilder::build_call_tool_result(
            200,
            &[0x89, 0x50, 0x4e, 0x47],
            Some("image/png"),
            false,
            16777216,
        );
        assert_eq!(res.is_error, Some(false));
        assert_eq!(res.content.len(), 1);
    }

    #[test]
    fn test_build_tool_call_response_truncated() {
        let res = ResponseBuilder::build_call_tool_result(
            200,
            b"partial data",
            Some("text/plain"),
            true,
            16777216,
        );
        assert_eq!(res.is_error, Some(true));
    }

    #[test]
    fn test_build_tool_call_response_json_populates_structured_content() {
        let ok = ResponseBuilder::build_call_tool_result(
            200,
            br#"{"id":42,"name":"doggie"}"#,
            Some("application/json; charset=utf-8"),
            false,
            16777216,
        );
        assert_eq!(ok.is_error, Some(false));
        assert_eq!(
            ok.structured_content,
            Some(serde_json::json!({"id": 42, "name": "doggie"}))
        );
        assert_eq!(ok.content.len(), 1);

        let err = ResponseBuilder::build_call_tool_result(
            500,
            br#"{"error":"boom"}"#,
            Some("application/problem+json"),
            false,
            16777216,
        );
        assert_eq!(err.is_error, Some(true));
        assert_eq!(
            err.structured_content,
            Some(serde_json::json!({"error": "boom"}))
        );
    }
}
