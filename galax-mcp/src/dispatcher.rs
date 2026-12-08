//! JSON-RPC 方法分发器:控制面短路与数据面转换的决策中枢。
//!
//! 详见设计文档 §6、§7。根据 JSON-RPC 方法决定处理路径:
//! - 控制面(initialize/ping/tools/list/通知等):网关自身生成 JSON-RPC 响应,短路返回;
//! - 数据面(tools/call):经 [`crate::request_builder::RequestBuilder`] 转换为 HTTP 请求,
//!   填充 `McpCtx` 后交回 `galax-core` 继续走转发链。

use crate::McpCtx;
use crate::TransportMode;
use crate::jsonrpc::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, RequestId, error_code};
use crate::protocol::method;
use crate::service::McpRegistry;
use serde_json::{Value, json};

/// 分发结果:决定 `galax-core` 后续走短路还是继续转发。
pub enum DispatchOutcome {
    /// 控制面:返回 JSON-RPC 响应体,HTTP 200。
    Response(JsonRpcResponse),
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
    /// 对一个 JSON-RPC 请求进行分发。
    ///
    /// `registry` 为当前生效的 MCP 服务注册表;`mcp_ctx` 已由调用方填入
    /// `service_name`(从请求路径解析)。分发过程会按需向 `mcp_ctx` 写入
    /// 数据面转发所需的方法/URI/body 与上游服务名。
    pub fn dispatch(
        registry: &McpRegistry,
        mcp_ctx: &mut McpCtx,
        request: &JsonRpcRequest,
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
                DispatchOutcome::Response(handle_tools_list(
                    registry,
                    mcp_ctx.service_name.as_deref(),
                    id,
                    cursor,
                ))
            }
            method::TOOLS_CALL => handle_tools_call(registry, mcp_ctx, request),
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

/// 服务端支持的 MCP 协议版本。
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26"];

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

/// 处理 initialize:与客户端协商 protocolVersion,返回 MCP Server 能力声明。
///
/// 客户端未携带版本或携带未知版本时,按传输模式回默认版本:
/// Streamable HTTP 传输遵循 2025-03-26 规范,要求 protocolVersion >= 2025-03-26
/// (旧版 2024-11-05 无流式语义,客户端会按错误规范解析响应);SSE 传输回
/// 2024-11-05 默认版本。客户端携带受支持版本时原样回显。
fn handle_initialize(
    id: Option<RequestId>,
    client_version: Option<&str>,
    transport: TransportMode,
) -> JsonRpcResponse {
    let negotiated = client_version
        .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(match transport {
            TransportMode::Streamable => "2025-03-26",
            TransportMode::Sse => crate::jsonrpc::LATEST_PROTOCOL_VERSION,
        });
    JsonRpcResponse::new(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": { "listChanged": true }
            },
            "serverInfo": {
                "name": "galax-mcp",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )
}

/// 处理 tools/list:收集工具并支持 Cursor 分页 (§3.16,单页上限 100)。
fn handle_tools_list(
    registry: &McpRegistry,
    service_name: Option<&str>,
    id: Option<RequestId>,
    cursor: Option<&str>,
) -> JsonRpcResponse {
    const PAGE_SIZE: usize = 100;
    let offset: usize = cursor.and_then(|c| c.parse().ok()).unwrap_or(0);
    let (paged_tools, total) = collect_paged_tools(registry, service_name, offset, PAGE_SIZE);
    let end = offset.saturating_add(PAGE_SIZE).min(total);

    if end < total {
        JsonRpcResponse::new(
            id,
            json!({
                "tools": paged_tools,
                "nextCursor": end.to_string()
            }),
        )
    } else {
        JsonRpcResponse::new(id, json!({ "tools": paged_tools }))
    }
}

/// 分页收集工具清单:先切片再序列化,避免全量工具列表序列化开销。
fn collect_paged_tools(
    registry: &McpRegistry,
    service_name: Option<&str>,
    offset: usize,
    page_size: usize,
) -> (Vec<Value>, usize) {
    match service_name {
        Some(name) => registry
            .get(name)
            .map(|s| {
                let tools = s.list_tools();
                let total = tools.len();
                if offset >= total {
                    return (Vec::new(), total);
                }
                let end = offset.saturating_add(page_size).min(total);
                let paged = tools[offset..end]
                    .iter()
                    .filter_map(|t| serde_json::to_value(t.as_ref()).ok())
                    .collect();
                (paged, total)
            })
            .unwrap_or((Vec::new(), 0)),
        // 聚合入口:工具名加 service_id 前缀,避免跨服务同名工具冲突(设计文档 §5.2)
        None => {
            let all = registry.aggregate_tools();
            let total = all.len();
            if offset >= total {
                return (Vec::new(), total);
            }
            let end = offset.saturating_add(page_size).min(total);
            let paged = all[offset..end]
                .iter()
                .filter_map(|(svc, t)| {
                    let mut val = serde_json::to_value(t.as_ref()).ok()?;
                    val["name"] = Value::String(format!("{}_{}", svc, t.name));
                    Some(val)
                })
                .collect();
            (paged, total)
        }
    }
}

/// 处理 tools/call:解析工具名与参数,查表后转换 HTTP 请求信息写入 mcp_ctx。
fn handle_tools_call(
    registry: &McpRegistry,
    mcp_ctx: &mut McpCtx,
    request: &JsonRpcRequest,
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
    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);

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

    if let Err(e) = crate::request_builder::RequestBuilder::build(mcp_ctx, tool, &arguments) {
        return dispatch_error(
            request,
            error_code::INTERNAL_ERROR,
            format!("构建上游请求失败: {e}"),
        );
    }
    DispatchOutcome::Forward
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openapi::ParsedToolPair;
    use crate::service::McpServiceRuntime;
    use crate::tools::McpRouteMetaInfo;
    use std::sync::Arc;

    fn make_registry() -> McpRegistry {
        let meta = McpRouteMetaInfo {
            tool_name: "getPetById".to_string(),
            description: "查询宠物".to_string(),
            input_schema: crate::tools::ToolInputSchema::default(),
            method: http::Method::GET,
            uri: "/pet/{petId}".to_string(),
            params_mapping: vec![crate::tools::ParamMapping {
                name: "petId".to_string(),
                location: crate::tools::ParamLocation::Path,
                required: true,
                raw_body: false,
            }],
            headers: vec![],
        };
        let p_tool =
            rmcp::model::Tool::new("getPetById", "查询宠物", Arc::new(serde_json::Map::new()));

        let svc = Arc::new(McpServiceRuntime::new(
            "petstore".to_string(),
            true,
            Some("petstore-service".to_string()),
            vec![ParsedToolPair {
                protocol_tool: p_tool,
                route_meta: meta,
            }],
        ));
        McpRegistry::new(vec![svc])
    }

    #[test]
    fn dispatch_initialize() {
        let reg = make_registry();
        let mut ctx = McpCtx::default();
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(RequestId::Integer(1)),
            method: "initialize".to_string(),
            params: Some(json!({ "protocolVersion": "2024-11-05" })),
            has_id: true,
        };
        match MethodDispatcher::dispatch(&reg, &mut ctx, &req) {
            DispatchOutcome::Response(resp) => {
                assert_eq!(resp.result["protocolVersion"], "2024-11-05");
                assert_eq!(resp.result["capabilities"]["tools"]["listChanged"], true);
            }
            _ => panic!("应返回 Response"),
        }
    }

    #[test]
    fn dispatch_initialize_defaults_by_transport_mode() {
        // 回归:Streamable 传输无/未知版本时须回 2025-03-26(旧实现一律回
        // 2024-11-05,不符合 2025-03-26 规范对协议版本 >= 2025-03-26 的要求);
        // SSE 传输无/未知版本时回 2024-11-05。
        let reg = make_registry();

        let mut ctx = McpCtx {
            transport_mode: crate::TransportMode::Streamable,
            ..Default::default()
        };
        for params in [None, Some(json!({ "protocolVersion": "1999-01-01" }))] {
            let req = JsonRpcRequest {
                jsonrpc: "2.0".to_string(),
                id: Some(RequestId::Integer(1)),
                method: "initialize".to_string(),
                params,
                has_id: true,
            };
            match MethodDispatcher::dispatch(&reg, &mut ctx, &req) {
                DispatchOutcome::Response(resp) => {
                    assert_eq!(resp.result["protocolVersion"], "2025-03-26");
                }
                _ => panic!("initialize 应返回 Response"),
            }
        }

        let mut ctx = McpCtx {
            transport_mode: crate::TransportMode::Sse,
            ..Default::default()
        };
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(RequestId::Integer(1)),
            method: "initialize".to_string(),
            params: None,
            has_id: true,
        };
        match MethodDispatcher::dispatch(&reg, &mut ctx, &req) {
            DispatchOutcome::Response(resp) => {
                assert_eq!(resp.result["protocolVersion"], "2024-11-05");
            }
            _ => panic!("initialize 应返回 Response"),
        }
    }

    #[test]
    fn dispatch_tools_list_pagination() {
        // 构造含 105 个工具的 registry
        let pairs: Vec<_> = (0..105)
            .map(|i| {
                let name = format!("tool_{i}");
                ParsedToolPair {
                    protocol_tool: rmcp::model::Tool::new(
                        name.clone(),
                        "desc",
                        Arc::new(serde_json::Map::new()),
                    ),
                    route_meta: McpRouteMetaInfo {
                        tool_name: name,
                        description: "desc".to_string(),
                        input_schema: crate::tools::ToolInputSchema::default(),
                        method: http::Method::GET,
                        uri: "/t".to_string(),
                        params_mapping: vec![],
                        headers: vec![],
                    },
                }
            })
            .collect();
        let svc = Arc::new(McpServiceRuntime::new(
            "s1".to_string(),
            true,
            Some("s1-svc".to_string()),
            pairs,
        ));
        let reg = McpRegistry::new(vec![svc]);
        let mut ctx = McpCtx {
            service_name: Some("s1".to_string()),
            ..Default::default()
        };

        // 第一页 (offset 0): 应包含 100 条 + nextCursor "100"
        let req1 = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(RequestId::Integer(1)),
            method: "tools/list".to_string(),
            params: None,
            has_id: true,
        };
        match MethodDispatcher::dispatch(&reg, &mut ctx, &req1) {
            DispatchOutcome::Response(resp) => {
                let tools = resp.result["tools"].as_array().unwrap();
                assert_eq!(tools.len(), 100);
                assert_eq!(resp.result["nextCursor"], "100");
            }
            _ => panic!("第一页应返回 Response"),
        }

        // 第二页 (cursor "100"): 应包含 5 条，且无 nextCursor
        let req2 = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(RequestId::Integer(2)),
            method: "tools/list".to_string(),
            params: Some(json!({ "cursor": "100" })),
            has_id: true,
        };
        match MethodDispatcher::dispatch(&reg, &mut ctx, &req2) {
            DispatchOutcome::Response(resp) => {
                let tools = resp.result["tools"].as_array().unwrap();
                assert_eq!(tools.len(), 5);
                assert!(resp.result.get("nextCursor").is_none());
            }
            _ => panic!("第二页应返回 Response"),
        }
    }

    #[test]
    fn dispatch_rejects_non_2_0_envelope() {
        let reg = make_registry();
        let mut ctx = McpCtx::default();
        // jsonrpc 字段为 "1.0":必须返回 INVALID_REQUEST(-32600),不得正常处理
        let req = JsonRpcRequest {
            jsonrpc: "1.0".to_string(),
            id: Some(RequestId::Integer(1)),
            method: "tools/list".to_string(),
            params: None,
            has_id: true,
        };
        match MethodDispatcher::dispatch(&reg, &mut ctx, &req) {
            DispatchOutcome::Error(err) => {
                assert_eq!(err.error.code, error_code::INVALID_REQUEST);
                assert_eq!(err.id, Some(RequestId::Integer(1)), "错误响应必须回显 id");
            }
            _ => panic!("非 2.0 信封应返回 Invalid Request"),
        }
    }

    #[test]
    fn dispatch_notification_tools_call_no_error_response() {
        let reg = make_registry();
        let mut ctx = McpCtx::default();
        // Notification 请求 (id 为 None) + 缺少 name 参数
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: "tools/call".to_string(),
            params: Some(json!({})),
            has_id: false,
        };
        match MethodDispatcher::dispatch(&reg, &mut ctx, &req) {
            DispatchOutcome::Accepted => {} // 必须返回 Accepted，不得产生 Error 响应
            _ => panic!("Notification 发生错误时应返回 Accepted 绝不发回 Error 响应"),
        }
    }

    /// 回归:显式 "id": null 的请求出错时必须回显 id:null 的错误响应,
    /// 不得被误判为通知吞成 Accepted(dispatch_error 判定依据是 has_id)。
    #[test]
    fn dispatch_null_id_request_error_echoes_null_id() {
        let reg = make_registry();
        let mut ctx = McpCtx::default();
        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: None, // 显式 "id": null
            method: "tools/call".to_string(),
            params: Some(json!({})), // 缺少 name -> INVALID_PARAMS
            has_id: true,
        };
        match MethodDispatcher::dispatch(&reg, &mut ctx, &req) {
            DispatchOutcome::Error(err) => {
                assert_eq!(err.id, None, "错误响应必须回显 id:null");
                assert_eq!(err.error.code, error_code::INVALID_PARAMS);
            }
            _ => panic!("null-id 请求出错时必须回 Error 响应,不得被当通知吞掉"),
        }
    }
}
