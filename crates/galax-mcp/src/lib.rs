//! galax-mcp:MCP(Model Context Protocol)接入模块的纯协议层。
//!
//! 本 crate 封装 MCP 协议的 JSON-RPC 2.0 消息模型、OpenAPI 到 MCP 工具的自动生成、
//! JSON-RPC 方法分发,以及 tools/call 到 HTTP 请求的双向转换。设计为不直接依赖
//! Pingora 的 `ProxyHttp` 生命周期,便于单测与复用;由 `galax-core` 在生命周期切面处调用。
//!
//! 详见 `docs/mcp_design.md`。

mod budget;
pub mod dispatcher;
pub mod gateway;
pub mod governance;
pub mod jsonrpc;
pub mod openapi;
pub mod protocol;
pub mod request_builder;
pub mod response_builder;
pub mod service;
pub mod session;
pub mod tools;
pub mod transport;

pub use budget::{McpMemoryBudget, McpMemoryReservation};
pub use dispatcher::{DispatchOutcome, MethodDispatcher, ToolsListPayload};
pub use galax_model::mcp::{McpUpstreamTarget, parse_mcp_upstream};
pub use gateway::{McpGatewaySnapshot, McpUpstreamConfig};
pub use governance::{McpCallerContext, McpToolGovernor, ToolGovernanceDenied, parse_comma_roles};
pub use jsonrpc::{
    JsonRpcError, JsonRpcRequest, JsonRpcResponse, JsonRpcResponseRef, LATEST_PROTOCOL_VERSION,
    RequestId,
};
pub use openapi::{
    ParsedToolPair, PrefetchedOpenapi, build_registry, build_registry_with_reuse,
    fetch_remote_openapi, parse_openapi, prefetch_openapi, prefetch_openapi_services,
    validate_remote_url_ssrf,
};
pub use protocol::{
    EndpointMatch, McpCustomPath, SseEndpointMode, match_endpoint, match_endpoint_custom,
};
pub use request_builder::{RequestBuildError, RequestBuilder};
pub use response_builder::{CallToolResultRef, ResponseBuilder};
pub use rmcp::model::CallToolResult;
pub use service::{McpRegistry, McpServiceRuntime, PrefetchedTools};
pub use session::{MAX_SSE_SESSIONS, SessionRegistry, SseEvent, SseReceiver};
pub use tools::{McpRouteMetaInfo, ParamLocation, ParamMapping};

use bytes::Bytes;
use http::Method;

/// MCP 传输模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportMode {
    #[default]
    Streamable,
    Sse,
}

/// 单次 MCP 请求的上下文,承载会话状态与数据面转换结果。
///
/// 由 `galax-core` 在 `request_filter` 阶段创建并挂载于 `GatewayCtx.protocol_state`,
/// 经分发器写回数据面转发信息后,在代理链各切面(`request_body_filter`/`upstream_peer`/
/// `upstream_request_filter`/`response_body_filter`)间传递。
#[derive(Debug)]
pub struct McpCtx {
    /// 命中的 MCP 服务名(从请求路径解析,聚合入口时为 `None`)。
    pub service_name: Option<String>,
    /// SSE 会话标识(Streamable HTTP 无状态时为 `None`)。
    pub session_id: Option<String>,
    /// 原始 JSON-RPC Request ID (用于控制面短路/转发回填)。
    pub request_id: Option<RequestId>,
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
    /// 逐块累积的上游响应体缓冲(供 `response_body_filter` 累积,end_of_stream 时转换)。
    pub upstream_body: Vec<u8>,
    /// 上游响应是否超过缓冲上限被截断(截断时返回错误标注,防 OOM)。
    pub body_truncated: bool,
    /// 上游响应的 Content-Type 报头。
    pub upstream_content_type: Option<String>,
    /// 请求开始时固定的 MCP 运行时快照，保证同一请求始终使用同版本配置。
    pub mcp_snapshot: Option<std::sync::Arc<McpGatewaySnapshot>>,
    /// 本请求生效的 MCP 上游响应体缓冲上限。
    pub response_buffer_limit: usize,
    /// 当前请求已预留的响应缓冲预算，随 `McpCtx` 析构自动归还。
    response_reservation: McpMemoryReservation,
    /// 已解析 JSON-RPC 请求体时持有的请求内存预算，随 `McpCtx` 析构自动归还。
    request_reservation: McpMemoryReservation,
    /// 传输协议模式 (Streamable | Sse)。
    pub transport_mode: TransportMode,
    /// 是否 JSON-RPC 通知(请求无 id):转发照常发生,但不得向客户端回发响应
    /// (2025-03-26 规范:通知不得有响应)。
    pub is_notification: bool,
    /// 调用方治理上下文（角色、调用方标识与关联 W3C `trace_id`）。
    pub caller: McpCallerContext,
}

impl Default for McpCtx {
    fn default() -> Self {
        Self {
            service_name: None,
            session_id: None,
            request_id: None,
            invoked_tool: None,
            upstream_service: None,
            rewritten_method: None,
            rewritten_uri: None,
            rewritten_body: None,
            rewritten_headers: None,
            new_body_len: None,
            upstream_body: Vec::new(),
            body_truncated: false,
            upstream_content_type: None,
            mcp_snapshot: None,
            response_buffer_limit: galax_model::DEFAULT_MCP_RESPONSE_BUFFER_LIMIT,
            response_reservation: McpMemoryReservation::default(),
            request_reservation: McpMemoryReservation::default(),
            transport_mode: TransportMode::Streamable,
            is_notification: false,
            caller: McpCallerContext::default(),
        }
    }
}

impl McpCtx {
    /// 尝试为上游响应体追加预留全局内存预算。
    pub fn try_reserve_response_bytes(&mut self, bytes: usize) -> bool {
        self.response_reservation.try_grow(bytes)
    }

    /// 接管 JSON-RPC 请求体预算租约，使解析后的请求生命周期仍受实例预算约束。
    pub fn set_request_reservation(&mut self, reservation: McpMemoryReservation) {
        self.request_reservation = reservation;
    }

    /// 返回当前请求体预算占用字节数。
    pub fn request_reserved_bytes(&self) -> usize {
        self.request_reservation.bytes()
    }

    /// 绑定当前网关实例的 MCP 响应缓冲预算。
    pub fn set_response_budget(&mut self, budget: McpMemoryBudget) {
        self.response_reservation = McpMemoryReservation::new(budget);
    }

    /// 立即归还当前请求已占用的响应缓冲预算。
    pub fn clear_response_reservation(&mut self) {
        self.response_reservation.clear();
    }

    /// 返回当前请求已占用的响应缓冲预算字节数。
    pub fn response_reserved_bytes(&self) -> usize {
        self.response_reservation.bytes()
    }
}

/// 从 MCP 服务 upstream 配置提取裸服务名(剥 `lb://`/`lbs://` 前缀,兼容裸名)。
///
/// 设计文档 §9.2 约定 `mcp_service.upstream` 使用 `lb://service` 形式(与普通路由一致),
/// 实际调 LB 时需剥前缀取服务名查 `services` 段。裸名(无前缀)也兼容,便于与
/// `services` 段键直配。
pub use galax_model::mcp::strip_upstream_prefix;
