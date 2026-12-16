//! 上游 HTTP 响应到 `rmcp::model::CallToolResult` 结果的转换器。
//!
//! 详见设计文档 §4.2。上游 HTTP 响应体作为 `ContentBlock` 返回;HTTP 非 2xx 时
//! 标记 `is_error = Some(true)`(工具执行错误,而非协议错误),供 LLM 自我纠错。
//! 支持图片格式原生生成 `ContentBlock::Image`。

use base64::Engine;
use rmcp::model::{CallToolResult, ContentBlock};
use serde::Serialize;
use serde::ser::SerializeMap;
use serde_json::value::RawValue;

/// 零 DOM 放大的 `CallToolResult` 序列化载荷。
///
/// # 设计原理（Why）
/// 上游 JSON 响应体在直出 paths 中可达 16MB：直接借用已验证语法合法的 `&RawValue`
/// 流式写出 `content`（单文本块）与 `structuredContent`，彻底消除 `from_slice::<Value>`、
/// `CallToolResult::structured` 内部 `to_string` 以及外层 `to_vec` 造成的三重内存放大。
pub enum CallToolResultRef<'a> {
    StructuredJson {
        text: &'a str,
        raw: &'a RawValue,
        is_error: bool,
    },
    Owned(CallToolResult),
}

#[derive(Serialize)]
struct TextBlockRef<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    text: &'a str,
}

impl Serialize for CallToolResultRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::StructuredJson {
                text,
                raw,
                is_error,
            } => {
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry("resultType", "complete")?;
                let content = [TextBlockRef { kind: "text", text }];
                map.serialize_entry("content", &content)?;
                map.serialize_entry("structuredContent", raw)?;
                map.serialize_entry("isError", is_error)?;
                map.end()
            }
            Self::Owned(res) => res.serialize(serializer),
        }
    }
}

#[inline]
fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

#[inline]
fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|win| win.eq_ignore_ascii_case(needle.as_bytes()))
}

/// 上游 HTTP 响应到 `CallToolResult` 结果的转换器。
pub struct ResponseBuilder;

impl ResponseBuilder {
    /// 构建借用型零 DOM 放大 `CallToolResultRef` 供网关热路径直接流式序列化。
    pub fn build_call_tool_result_ref<'a>(
        status: u16,
        body: &'a [u8],
        content_type: Option<&str>,
        body_truncated: bool,
        limit: usize,
    ) -> CallToolResultRef<'a> {
        let is_error = !(200..300).contains(&status);
        let ct = content_type.unwrap_or("");
        if !body_truncated
            && !starts_with_ignore_ascii_case(ct, "image/")
            && contains_ignore_ascii_case(ct, "json")
            && let Ok(raw_text) = std::str::from_utf8(body)
        {
            let trimmed = raw_text.trim();
            if let Ok(raw) = serde_json::from_str::<&RawValue>(trimmed) {
                return CallToolResultRef::StructuredJson {
                    text: trimmed,
                    raw,
                    is_error,
                };
            }
        }
        CallToolResultRef::Owned(Self::build_non_structured_or_fallback(
            status,
            body,
            ct,
            body_truncated,
            limit,
        ))
    }

    /// 将上游响应体转为 `rmcp::model::CallToolResult` 结果（完整拥有型接口）。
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
        let ct = content_type.unwrap_or("");
        if !body_truncated
            && !starts_with_ignore_ascii_case(ct, "image/")
            && contains_ignore_ascii_case(ct, "json")
            && let Ok(json_value) = serde_json::from_slice::<serde_json::Value>(body)
        {
            return if is_error {
                CallToolResult::structured_error(json_value)
            } else {
                CallToolResult::structured(json_value)
            };
        }

        Self::build_non_structured_or_fallback(status, body, ct, body_truncated, limit)
    }

    fn build_non_structured_or_fallback(
        status: u16,
        body: &[u8],
        ct: &str,
        body_truncated: bool,
        limit: usize,
    ) -> CallToolResult {
        let is_error = !(200..300).contains(&status);

        if body_truncated {
            return CallToolResult::error(vec![ContentBlock::text(format!(
                "[上游响应超过缓冲上限 ({limit} 字节), 已截断]"
            ))]);
        }

        let block = if starts_with_ignore_ascii_case(ct, "image/") {
            // SVG 是文本/XML 而非栅格位图:走文本分支,让 LLM 直接读 XML。
            // 旧实现落入下方 "image/png" 兜底,base64 标错 MIME,LLM 拿到无法
            // 渲染的损坏图片(图表类 API 常见返回 image/svg+xml)。
            if contains_ignore_ascii_case(ct, "svg") {
                let text = String::from_utf8_lossy(body).into_owned();
                ContentBlock::text(text)
            } else {
                let mime = if contains_ignore_ascii_case(ct, "png") {
                    "image/png"
                } else if contains_ignore_ascii_case(ct, "jpeg")
                    || contains_ignore_ascii_case(ct, "jpg")
                {
                    "image/jpeg"
                } else if contains_ignore_ascii_case(ct, "gif") {
                    "image/gif"
                } else if contains_ignore_ascii_case(ct, "webp") {
                    "image/webp"
                } else {
                    "image/png"
                };
                let b64 = base64::engine::general_purpose::STANDARD.encode(body);
                ContentBlock::image(b64, mime)
            }
        } else {
            let is_text = if !ct.is_empty() {
                contains_ignore_ascii_case(ct, "text/")
                    || contains_ignore_ascii_case(ct, "json")
                    || contains_ignore_ascii_case(ct, "xml")
                    || contains_ignore_ascii_case(ct, "yaml")
                    || contains_ignore_ascii_case(ct, "javascript")
                    || contains_ignore_ascii_case(ct, "html")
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

    #[test]
    fn test_build_call_tool_result_ref_matches_owned_schema() {
        let raw_body = br#"  {"id":42,"name":"doggie"}  "#;
        let payload = ResponseBuilder::build_call_tool_result_ref(
            200,
            raw_body,
            Some("Application/JSON; charset=utf-8"),
            false,
            16777216,
        );
        assert!(matches!(payload, CallToolResultRef::StructuredJson { .. }));
        let serialized: serde_json::Value = serde_json::to_value(&payload).unwrap();
        assert_eq!(serialized["resultType"], "complete");
        assert_eq!(serialized["isError"], false);
        assert_eq!(
            serialized["structuredContent"],
            serde_json::json!({"id": 42, "name": "doggie"})
        );
        assert_eq!(serialized["content"][0]["type"], "text");
    }
}
