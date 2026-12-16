//! SSE 传输(2024-11-05):消息端点 URL 构建。
//!
//! 详见设计文档 §5.4:SSE 端点形态由全局 `sse_endpoint_mode` 切换,核心差异是
//! `endpoint` 事件里下发的消息端点 URL 形态。本模块仅提供 URL 构建(纯逻辑,
//! 不依赖 Pingora),SSE 长连接读写由 `galax-core` 驱动。

use crate::protocol::SseEndpointMode;

/// 构建下发给客户端的消息端点 URL(POST 发 JSON-RPC 的目标)。
///
/// 详见设计文档 §5.4:
/// - merged 模式:下发 `{base}/sse?session_id=xxx`(GET/POST 共用 `/sse`,靠方法区分)
/// - separated 模式:下发 `{base}/messages?session_id=xxx`(POST 走 `/messages`,路径物理隔离)
///
/// `service_name` 为 `None` 时为聚合入口。
pub fn build_message_endpoint(
    prefix: &str,
    service_name: Option<&str>,
    session_id: &str,
    mode: SseEndpointMode,
) -> String {
    let trimmed_prefix = prefix.trim_end_matches('/');
    let base = match service_name {
        Some(name) => format!("{trimmed_prefix}/{name}"),
        None => trimmed_prefix.to_string(),
    };
    let suffix = match mode {
        SseEndpointMode::Merged => "sse",
        SseEndpointMode::Separated => "messages",
    };
    format!("{base}/{suffix}?session_id={session_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_uses_sse() {
        let url = build_message_endpoint(
            "/mcp-servers",
            Some("petstore"),
            "abc",
            SseEndpointMode::Merged,
        );
        assert_eq!(url, "/mcp-servers/petstore/sse?session_id=abc");
    }

    #[test]
    fn separated_uses_messages() {
        let url = build_message_endpoint(
            "/mcp-servers",
            Some("petstore"),
            "abc",
            SseEndpointMode::Separated,
        );
        assert_eq!(url, "/mcp-servers/petstore/messages?session_id=abc");
    }

    #[test]
    fn aggregate_endpoint() {
        let url = build_message_endpoint("/mcp-servers", None, "abc", SseEndpointMode::Merged);
        assert_eq!(url, "/mcp-servers/sse?session_id=abc");
    }
}
