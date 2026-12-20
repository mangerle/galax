//! JSON-RPC 方法分发器:控制面短路与数据面转换的决策中枢。
//!
//! 详见设计文档 §6、§7。根据 JSON-RPC 方法决定处理路径:
//! - 控制面(initialize/ping/tools/list/通知等):网关自身生成 JSON-RPC 响应,短路返回;
//! - 数据面(tools/call):经 [`crate::request_builder::RequestBuilder`] 转换为 HTTP 请求,
//!   填充 `McpCtx` 后交回 `galax-core` 继续走转发链。

use crate::McpCtx;
use crate::TransportMode;
use crate::governance::{EmptyCallerView, McpCallerView};
use crate::jsonrpc::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, RequestId, error_code};
use crate::protocol::method;
use crate::service::McpRegistry;
use rmcp::model::{
    CacheScope, DiscoverResult, Implementation, InitializeResult, ProtocolVersion,
    ServerCapabilities, ToolsCapability,
};
use serde::Serialize;
use serde_json::{Value, json, value::RawValue};
use std::sync::{Arc, OnceLock};

/// 零 `Value` 克隆的 `tools/list` 分页响应载荷。
///
/// 通过共享 `Arc<[Box<RawValue>]>` 切片按 `[offset..end]` 直接流式输出预序列化工具 JSON，
/// 彻底消除每页多达 100 个复杂 Tool Schema 的深拷贝开销。
pub struct ToolsListPayload {
    pub id: Option<RequestId>,
    tools: Arc<[Box<RawValue>]>,
    offset: usize,
    end: usize,
    next_cursor: Option<String>,
    ttl_ms: u64,
    cache_scope: CacheScope,
}

impl ToolsListPayload {
    /// 返回当前页包含的工具数量。
    #[inline]
    pub fn page_len(&self) -> usize {
        self.end.saturating_sub(self.offset)
    }

    /// 返回下一页分页游标（若存在）。
    #[inline]
    pub fn next_cursor(&self) -> Option<&str> {
        self.next_cursor.as_deref()
    }
}

#[derive(Serialize)]
struct ToolsListResultRef<'a> {
    #[serde(rename = "resultType")]
    result_type: &'static str,
    tools: &'a [Box<RawValue>],
    #[serde(rename = "nextCursor", skip_serializing_if = "Option::is_none")]
    next_cursor: Option<&'a str>,
    #[serde(rename = "ttlMs")]
    ttl_ms: u64,
    #[serde(rename = "cacheScope")]
    cache_scope: CacheScope,
}

impl Serialize for ToolsListPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let slice = self.tools.get(self.offset..self.end).unwrap_or_default();
        let result = ToolsListResultRef {
            result_type: "complete",
            tools: slice,
            next_cursor: self.next_cursor.as_deref(),
            ttl_ms: self.ttl_ms,
            cache_scope: self.cache_scope,
        };
        crate::jsonrpc::JsonRpcResponseRef::new(self.id.as_ref(), &result).serialize(serializer)
    }
}

/// 分发结果:决定 `galax-core` 后续走短路还是继续转发。
pub enum DispatchOutcome {
    /// 控制面:返回 JSON-RPC 响应体,HTTP 200。
    Response(JsonRpcResponse),
    /// 控制面 `tools/list` 分页响应（零克隆直出预序列化 Tool RawValue）。
    ToolsList(ToolsListPayload),
    /// 通知/SSE POST:HTTP 202 Accepted,无 JSON-RPC body。
    Accepted,
    /// 数据面:已填充 `mcp_ctx` 的转发信息,`galax-core` 应继续走转发链。
    Forward,
    /// JSON-RPC 错误,HTTP 200 + error body。
    Error(JsonRpcError),
}

/// 方法分发器。
pub struct MethodDispatcher;

impl MethodDispatcher {
    /// 对一个 JSON-RPC 请求进行分发（使用空调用方视图，适用于无 HTTP 头上下文场景）。
    pub fn dispatch(
        registry: &McpRegistry,
        mcp_ctx: &mut McpCtx,
        request: &JsonRpcRequest,
    ) -> DispatchOutcome {
        Self::dispatch_with_caller(registry, mcp_ctx, request, &EmptyCallerView)
    }

    /// 对一个 JSON-RPC 请求进行分发，并在 `tools/call` 命中目标服务后按需通过 `caller` 视图读取治理头。
    ///
    /// `registry` 为当前生效的 MCP 服务注册表；`mcp_ctx` 已由调用方填入
    /// `service_name`（从请求路径解析）。分发过程会按需向 `mcp_ctx` 写入
    /// 数据面转发所需的方法/URI/body 与上游服务名。
    pub fn dispatch_with_caller<V: McpCallerView + ?Sized>(
        registry: &McpRegistry,
        mcp_ctx: &mut McpCtx,
        request: &JsonRpcRequest,
        caller: &V,
    ) -> DispatchOutcome {
        // JSON-RPC 2.0 信封校验:jsonrpc 字段必须是 "2.0",其他任何值
        // ("1.0"、空串等)都构成 Invalid Request(-32600)。若不校验,
        // 协议版本不符的请求会被当作 2.0 正常处理,行为不可预期。
        if request.jsonrpc != crate::jsonrpc::JSONRPC_VERSION {
            return dispatch_error(
                request,
                error_code::INVALID_REQUEST,
                format!(
                    "jsonrpc 版本不合法: 期望 \"2.0\",实际 \"{}\"",
                    request.jsonrpc
                ),
            );
        }
        let id = request.id.clone();
        match request.method.as_str() {
            method::INITIALIZE => {
                let client_version = request
                    .params
                    .as_ref()
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(|v| v.as_str());
                DispatchOutcome::Response(handle_initialize(
                    id,
                    client_version,
                    mcp_ctx.transport_mode,
                ))
            }
            method::SERVER_DISCOVER => DispatchOutcome::Response(handle_discover(id)),
            method::PING => DispatchOutcome::Response(JsonRpcResponse::new(id, json!({}))),
            method::NOTIFICATIONS_INITIALIZED
            | method::NOTIFICATIONS_CANCELLED
            | method::NOTIFICATIONS_ROOTS_LIST_CHANGED => DispatchOutcome::Accepted,
            method::TOOLS_LIST => {
                let cursor = request
                    .params
                    .as_ref()
                    .and_then(|p| p.get("cursor"))
                    .and_then(|v| v.as_str());
                handle_tools_list(registry, mcp_ctx.service_name.as_deref(), request, cursor)
            }
            method::TOOLS_CALL => handle_tools_call(registry, mcp_ctx, request, caller),
            method::COMPLETION_COMPLETE => DispatchOutcome::Response(JsonRpcResponse::new(
                id,
                json!({ "completion": { "values": [], "total": 0 } }),
            )),
            method::SAMPLING_CREATE_MESSAGE => dispatch_error(
                request,
                error_code::METHOD_NOT_FOUND,
                "sampling/createMessage 暂不支持",
            ),
            _ => dispatch_error(
                request,
                error_code::METHOD_NOT_FOUND,
                format!("未知方法: {}", request.method),
            ),
        }
    }
}

/// 默认协议结果缓存有效期（毫秒，SEP-2549）。
const DEFAULT_METADATA_CACHE_TTL_MS: u64 = 60_000;

/// 构建服务端能力声明（开启工具能力与变更通知能力）。
fn server_capabilities() -> ServerCapabilities {
    let mut tools = ToolsCapability::default();
    tools.list_changed = Some(true);
    let mut caps = ServerCapabilities::default();
    caps.tools = Some(tools);
    caps
}

/// 构建服务端实现元信息。
fn server_implementation() -> Implementation {
    Implementation::new("galax-mcp", env!("CARGO_PKG_VERSION"))
}

/// 将 rmcp 强类型结果序列化为 JSON-RPC `Value`。
fn serialize_result<T: serde::Serialize>(result: &T, label: &str) -> Value {
    serde_json::to_value(result).unwrap_or_else(|error| {
        log::error!("序列化 MCP {label} 响应失败，回退空对象: {error}");
        json!({})
    })
}

/// 错误分发辅助函数:针对 Notification (id 字段**缺席**)绝不发回 Error 响应,
/// 统一转换为 Accepted (§3.4)。判定依据是 `has_id` 而非 `id.is_none()`——
/// 显式 `"id": null` 是合法 id 的请求,出错时必须回显 `id: null` 的错误
/// (用 id.is_none() 判定会把 null-id 请求的错误静默吞成 Accepted)。
fn dispatch_error(request: &JsonRpcRequest, code: i32, msg: impl Into<String>) -> DispatchOutcome {
    if !request.has_id {
        DispatchOutcome::Accepted
    } else {
        DispatchOutcome::Error(JsonRpcError::new(request.id.clone(), code, msg.into()))
    }
}

/// 处理 `server/discover`（MCP 2026-07-28 无状态发现入口，SEP-2575 + SEP-2549）。
fn handle_discover(id: Option<RequestId>) -> JsonRpcResponse {
    let result = DiscoverResult::new(
        ProtocolVersion::KNOWN_VERSIONS.to_vec(),
        server_capabilities(),
    )
    .with_server_info(server_implementation())
    .with_ttl_ms(DEFAULT_METADATA_CACHE_TTL_MS)
    .with_cache_scope(CacheScope::Public);
    JsonRpcResponse::new(id, serialize_result(&result, "server/discover"))
}

/// 处理 initialize:与客户端协商 protocolVersion,返回强类型 `InitializeResult`。
///
/// 使用 `rmcp::model::ProtocolVersion::KNOWN_VERSIONS` 中支持握手的版本
/// (`has_initialize()`)进行协商：Streamable 默认返回 `LATEST_WITH_INITIALIZE`
/// (`2025-11-25`)，SSE 默认返回 `2024-11-05`；客户端携带受支持握手版本时原样回显。
fn handle_initialize(
    id: Option<RequestId>,
    client_version: Option<&str>,
    transport: TransportMode,
) -> JsonRpcResponse {
    let negotiated = client_version
        .and_then(|v| {
            ProtocolVersion::KNOWN_VERSIONS
                .iter()
                .find(|known| known.as_str() == v && known.has_initialize())
                .cloned()
        })
        .unwrap_or(match transport {
            TransportMode::Streamable => ProtocolVersion::LATEST_WITH_INITIALIZE,
            TransportMode::Sse => ProtocolVersion::V_2024_11_05,
        });

    let mut result = InitializeResult::default();
    result.protocol_version = negotiated;
    result.capabilities = server_capabilities();
    result.server_info = server_implementation();

    JsonRpcResponse::new(id, serialize_result(&result, "initialize"))
}

/// 处理 `tools/list`：校验游标并使用预序列化切片零深拷贝分页输出 (§3.16, 单页上限 100)。
fn handle_tools_list(
    registry: &McpRegistry,
    service_name: Option<&str>,
    request: &JsonRpcRequest,
    cursor: Option<&str>,
) -> DispatchOutcome {
    const PAGE_SIZE: usize = 100;
    let offset: usize = match cursor {
        None => 0,
        Some(raw) => match raw.parse::<usize>() {
            Ok(parsed) => parsed,
            Err(_) => {
                return dispatch_error(
                    request,
                    error_code::INVALID_PARAMS,
                    format!("tools/list 分页游标格式非法: {raw}"),
                );
            }
        },
    };
    let (tools, total) = collect_paged_tools(registry, service_name);
    let offset = offset.min(total);
    let end = offset.saturating_add(PAGE_SIZE).min(total);
    let next_cursor = (end < total).then(|| end.to_string());

    DispatchOutcome::ToolsList(ToolsListPayload {
        id: request.id.clone(),
        tools,
        offset,
        end,
        next_cursor,
        ttl_ms: DEFAULT_METADATA_CACHE_TTL_MS,
        cache_scope: CacheScope::Public,
    })
}

/// 获取构建期预序列化好的工具原始 JSON 切片句柄（仅一次 `Arc` 计数增加，零对象克隆）。
fn collect_paged_tools(
    registry: &McpRegistry,
    service_name: Option<&str>,
) -> (Arc<[Box<RawValue>]>, usize) {
    static EMPTY_RAW_TOOLS: OnceLock<Arc<[Box<RawValue>]>> = OnceLock::new();
    let tools = match service_name {
        Some(name) => registry
            .get(name)
            .map(|service| service.tool_raw_values().clone())
            .unwrap_or_else(|| EMPTY_RAW_TOOLS.get_or_init(|| Arc::from([])).clone()),
        // 聚合入口的 `{service_id}_{tool}` 名称、冲突去重与序列化均在快照构建期完成。
        None => registry.aggregate_tool_raw_values().clone(),
    };
    let total = tools.len();
    (tools, total)
}

/// 处理 tools/call:解析工具名与参数,查表后转换 HTTP 请求信息写入 mcp_ctx。
fn handle_tools_call<V: McpCallerView + ?Sized>(
    registry: &McpRegistry,
    mcp_ctx: &mut McpCtx,
    request: &JsonRpcRequest,
    caller: &V,
) -> DispatchOutcome {
    let params = match request.params.as_ref() {
        Some(Value::Object(map)) => map,
        _ => {
            return dispatch_error(
                request,
                error_code::INVALID_PARAMS,
                "tools/call 缺少参数对象",
            );
        }
    };
    let tool_name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => {
            return dispatch_error(
                request,
                error_code::INVALID_PARAMS,
                "tools/call 缺少 name 字段",
            );
        }
    };
    let arguments = params.get("arguments").unwrap_or(&Value::Null);

    // 查找工具:单服务入口限定服务;聚合入口按 {service}_{tool} 前缀反查
    let (service, tool) = match mcp_ctx.service_name.as_deref() {
        Some(name) => match registry.get(name) {
            Some(s) => match s.find_tool(&tool_name) {
                Some(t) => (s, t),
                None => {
                    return dispatch_error(
                        request,
                        error_code::INVALID_PARAMS,
                        format!("未找到工具: {tool_name}"),
                    );
                }
            },
            None => {
                return dispatch_error(
                    request,
                    error_code::INVALID_PARAMS,
                    format!("未找到 MCP 服务: {name}"),
                );
            }
        },
        None => match registry.find_service_by_tool(&tool_name) {
            Some(pair) => pair,
            None => {
                return dispatch_error(
                    request,
                    error_code::INVALID_PARAMS,
                    format!("未找到工具: {tool_name}"),
                );
            }
        },
    };

    // 工具级 RBAC 权限校验、有界令牌桶限流与 W3C Trace 审计
    if let Err(denied) = service
        .governor()
        .evaluate_call(&service.id, &tool.tool_name, caller)
    {
        return match denied {
            crate::governance::ToolGovernanceDenied::Forbidden(msg) => {
                dispatch_error(request, error_code::FORBIDDEN, msg)
            }
            crate::governance::ToolGovernanceDenied::RateLimited(msg) => {
                dispatch_error(request, error_code::RATE_LIMITED, msg)
            }
        };
    }

    // upstream 未配置 -> INVALID_PARAMS
    let Some(upstream) = service.upstream.clone() else {
        return dispatch_error(
            request,
            error_code::INVALID_PARAMS,
            format!("MCP 服务 [{}] 未配置 upstream", service.id),
        );
    };

    // 记录被调工具与上游,供 galax-core 转发链使用
    mcp_ctx.invoked_tool = Some(tool_name);
    mcp_ctx.upstream_service = Some(upstream);
    // 通知(请求**缺席** id 字段)不得回发响应:标记后数据面照常转发,
    // 但响应不再包装回写。显式 "id": null 不是通知(见 JsonRpcRequest::has_id),
    // 其响应必须回显 "id": null。
    mcp_ctx.is_notification = !request.has_id;

    // 校验必填参数:required 参数缺失或为 null 时返回 INVALID_PARAMS
    for pm in &tool.params_mapping {
        if pm.required && matches!(arguments.get(&pm.name), None | Some(Value::Null)) {
            return dispatch_error(
                request,
                error_code::INVALID_PARAMS,
                format!("缺少必填参数: {}", pm.name),
            );
        }
    }

    if let Err(error) = crate::request_builder::RequestBuilder::build(mcp_ctx, tool, arguments) {
        let (code, message) = match error {
            crate::request_builder::RequestBuildError::InvalidPathParameter { .. }
            | crate::request_builder::RequestBuildError::InvalidHeaderParameter { .. } => {
                (error_code::INVALID_PARAMS, format!("工具参数非法: {error}"))
            }
            crate::request_builder::RequestBuildError::SerializeBody { .. } => (
                error_code::INTERNAL_ERROR,
                format!("构建上游请求失败: {error}"),
            ),
        };
        return dispatch_error(request, code, message);
    }
    DispatchOutcome::Forward
}

#[cfg(test)]
#[path = "dispatcher/tests.rs"]
mod tests;
