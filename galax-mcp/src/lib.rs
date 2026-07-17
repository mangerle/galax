//! galax-mcp:MCP(Model Context Protocol)接入模块的纯协议层。
//!
//! 本 crate 封装 MCP 协议的 JSON-RPC 2.0 消息模型、OpenAPI 到 MCP 工具的自动生成、
//! JSON-RPC 方法分发,以及 tools/call 到 HTTP 请求的双向转换。设计为不直接依赖
//! Pingora 的 `ProxyHttp` 生命周期,便于单测与复用;由 `galax-core` 在生命周期切面处调用。
//!
//! 详见 `docs/mcp_design.md`。

pub mod dispatcher;
pub mod jsonrpc;
pub mod openapi;
pub mod protocol;
pub mod request_builder;
pub mod response_builder;
pub mod service;
pub mod session;
pub mod tools;
pub mod transport;

pub use dispatcher::{DispatchOutcome, MethodDispatcher};
pub use jsonrpc::{
    JsonRpcError, JsonRpcRequest, JsonRpcResponse, LATEST_PROTOCOL_VERSION, RequestId,
};
pub use protocol::{EndpointMatch, SseEndpointMode, match_endpoint, match_endpoint_custom};
pub use response_builder::ResponseBuilder;
pub use service::{McpRegistry, McpServiceRuntime};
pub use session::{SessionRegistry, SseEvent};
pub use tools::{McpRouteMetaInfo, ParamLocation, ParamMapping, ToolInputSchema};

use bytes::Bytes;
use http::Method;

/// 单次 MCP 请求的上下文,承载会话状态与数据面转换结果。
///
/// 由 `galax-core` 在 `request_filter` 阶段创建并填充 `service_name`,经分发器
/// 写入数据面转发信息后,在转发链各切面(`request_body_filter`/`upstream_peer`/
/// `upstream_request_filter`/`upstream_response_body_filter`)间传递。
#[derive(Debug, Default)]
pub struct McpCtx {
    /// 命中的 MCP 服务名(从请求路径解析,聚合入口时为 `None`)。
    pub service_name: Option<String>,
    /// SSE 会话标识(Streamable HTTP 无状态时为 `None`)。
    pub session_id: Option<String>,
    /// 解析后的 JSON-RPC 请求(数据面转发时用于提取 id 供响应回填)。
    pub jsonrpc_request: Option<JsonRpcRequest>,
    /// 被调用的工具名(供工具级治理:限流、审计)。
    pub invoked_tool: Option<String>,
    /// tools/call 转发的上游服务名(供 `upstream_peer` 调 LB 选实例)。
    pub upstream_service: Option<String>,
    /// tools/call 转换出的 HTTP 方法(供 `request_filter` 末尾改写请求行)。
    pub rewritten_method: Option<Method>,
    /// tools/call 转换出的 HTTP 路径与 query(供 `request_filter` 末尾改写请求行)。
    pub rewritten_uri: Option<String>,
    /// tools/call 转换出的请求体(供 `request_body_filter` 替换)。
    pub rewritten_body: Option<Bytes>,
    /// tools/call 从 arguments 提取的动态请求头(供 `upstream_request_filter` 设置)。
    pub rewritten_headers: Option<Vec<(String, String)>>,
    /// 改写后请求体长度(供 `upstream_request_filter` 设置 Content-Length)。
    pub new_body_len: Option<usize>,
    /// 上游响应体缓冲(供 `upstream_response_body_filter` 逐块累积,end_of_stream 时转换)。
    pub upstream_body: Option<Vec<u8>>,
    /// 上游响应是否超过缓冲上限被截断(截断时返回错误标注,防 OOM)。
    pub body_truncated: bool,
    /// 上游响应的 Content-Type 报头。
    pub upstream_content_type: Option<String>,
}

/// 从 MCP 服务 upstream 配置提取裸服务名(剥 `lb://`/`lbs://` 前缀,兼容裸名)。
///
/// 设计文档 §9.2 约定 `mcp_service.upstream` 使用 `lb://service` 形式(与普通路由一致),
/// 实际调 LB 时需剥前缀取服务名查 `services` 段。裸名(无前缀)也兼容,便于与
/// `services` 段键直配。
pub fn strip_upstream_prefix(upstream: &str) -> &str {
    upstream
        .strip_prefix("lb://")
        .or_else(|| upstream.strip_prefix("lbs://"))
        .unwrap_or(upstream)
}
