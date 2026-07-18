//! JSON-RPC 方法分发器:控制面短路与数据面转换的决策中枢。
//!
//! 详见设计文档 §6、§7。根据 JSON-RPC 方法决定处理路径:
//! - 控制面(initialize/ping/tools/list/通知等):网关自身生成 JSON-RPC 响应,短路返回;
//! - 数据面(tools/call):经 [`crate::request_builder::RequestBuilder`] 转换为 HTTP 请求,
//!   填充 `McpCtx` 后交回 `galax-core` 继续走转发链。

use crate::McpCtx;
use crate::jsonrpc::{JsonRpcError, JsonRpcRequest, JsonRpcResponse, RequestId, error_code};
use crate::protocol::method;
use crate::service::McpRegistry;
use crate::tools::McpRouteMetaInfo;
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
        let id = request.id.clone();
        match request.method.as_str() {
            method::INITIALIZE => {
                let client_version = request
                    .params
                    .as_ref()
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(|v| v.as_str());
                DispatchOutcome::Response(handle_initialize(id, client_version))
            }
            method::PING => DispatchOutcome::Response(JsonRpcResponse::new(id, json!({}))),
            method::NOTIFICATIONS_INITIALIZED
            | method::NOTIFICATIONS_CANCELLED
            | method::NOTIFICATIONS_ROOTS_LIST_CHANGED => DispatchOutcome::Accepted,
            method::TOOLS_LIST => {
                let tools = collect_tools(registry, mcp_ctx.service_name.as_deref());
                DispatchOutcome::Response(JsonRpcResponse::new(id, json!({ "tools": tools })))
            }
            method::TOOLS_CALL => handle_tools_call(registry, mcp_ctx, request, id),
            method::COMPLETION_COMPLETE => DispatchOutcome::Response(JsonRpcResponse::new(
                id,
                json!({ "completion": { "values": [], "total": 0 } }),
            )),
            method::SAMPLING_CREATE_MESSAGE => DispatchOutcome::Error(JsonRpcError::new(
                id,
                error_code::METHOD_NOT_FOUND,
                "sampling/createMessage 暂不支持",
            )),
            _ => DispatchOutcome::Error(JsonRpcError::new(
                id,
                error_code::METHOD_NOT_FOUND,
                format!("未知方法: {}", request.method),
            )),
        }
    }
}

/// 服务端支持的 MCP 协议版本。
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05"];

/// 处理 initialize:与客户端协商 protocolVersion,返回 MCP Server 能力声明。
///
/// 协商规则(设计文档 §7.3):若客户端请求版本在支持列表内,返回该版本;
/// 否则返回服务端支持的最高版本(LATEST),由客户端决定是否接受。
fn handle_initialize(id: Option<RequestId>, client_version: Option<&str>) -> JsonRpcResponse {
    let negotiated = client_version
        .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(crate::jsonrpc::LATEST_PROTOCOL_VERSION);
    JsonRpcResponse::new(
        id,
        json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": "galax-mcp",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )
}

/// 收集工具清单:单服务入口取该服务工具,聚合入口合并所有已启用服务工具。
fn collect_tools(registry: &McpRegistry, service_name: Option<&str>) -> Vec<Value> {
    match service_name {
        Some(name) => registry
            .get(name)
            .map(|s| s.list_tools().iter().map(|t| tool_to_json(t)).collect())
            .unwrap_or_default(),
        // 聚合入口:工具名加 service_id 前缀,避免跨服务同名工具冲突(设计文档 §5.2)
        None => registry
            .aggregate_tools()
            .iter()
            .map(|(svc, t)| {
                let mut json = tool_to_json(t);
                json["name"] = Value::String(format!("{}_{}", svc, t.tool_name));
                json
            })
            .collect(),
    }
}

/// 将工具元信息序列化为 MCP Tool JSON(tools/list 响应项)。
fn tool_to_json(meta: &McpRouteMetaInfo) -> Value {
    json!({
        "name": meta.tool_name,
        "description": meta.description,
        "inputSchema": meta.input_schema,
    })
}

/// 处理 tools/call:解析工具名与参数,查表后转换 HTTP 请求信息写入 mcp_ctx。
fn handle_tools_call(
    registry: &McpRegistry,
    mcp_ctx: &mut McpCtx,
    request: &JsonRpcRequest,
    id: Option<RequestId>,
) -> DispatchOutcome {
    let params = match request.params.as_ref() {
        Some(Value::Object(map)) => map,
        _ => {
            return DispatchOutcome::Error(JsonRpcError::new(
                id,
                error_code::INVALID_PARAMS,
                "tools/call 缺少参数对象",
            ));
        }
    };
    let tool_name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n.to_string(),
        None => {
            return DispatchOutcome::Error(JsonRpcError::new(
                id,
                error_code::INVALID_PARAMS,
                "tools/call 缺少 name 字段",
            ));
        }
    };
    let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);

    // 查找工具:单服务入口限定服务;聚合入口按 {service}_{tool} 前缀反查
    let (service, tool) = match mcp_ctx.service_name.as_deref() {
        Some(name) => match registry.get(name) {
            Some(s) => match s.find_tool(&tool_name) {
                Some(t) => (s, t),
                None => {
                    return DispatchOutcome::Error(JsonRpcError::new(
                        id,
                        error_code::INVALID_PARAMS,
                        format!("未找到工具: {tool_name}"),
                    ));
                }
            },
            None => {
                return DispatchOutcome::Error(JsonRpcError::new(
                    id,
                    error_code::INVALID_PARAMS,
                    format!("未找到 MCP 服务: {name}"),
                ));
            }
        },
        None => match registry.find_service_by_tool(&tool_name) {
            Some(pair) => pair,
            None => {
                return DispatchOutcome::Error(JsonRpcError::new(
                    id,
                    error_code::INVALID_PARAMS,
                    format!("未找到工具: {tool_name}"),
                ));
            }
        },
    };

    // upstream 未配置 -> INVALID_PARAMS(而非推迟到 upstream_peer 报 pingora 错误)
    let Some(upstream) = service.upstream.clone() else {
        return DispatchOutcome::Error(JsonRpcError::new(
            id,
            error_code::INVALID_PARAMS,
            format!("MCP 服务 [{}] 未配置 upstream", service.id),
        ));
    };

    // 记录被调工具与上游,供 galax-core 转发链使用
    mcp_ctx.invoked_tool = Some(tool_name);
    mcp_ctx.upstream_service = Some(upstream);
    // 保留原始 JSON-RPC 请求(含 id),供响应转换阶段回填
    mcp_ctx.jsonrpc_request = Some(request.clone());

    // 校验必填参数:required 参数缺失或为 null 时返回 INVALID_PARAMS,
    // 避免 path 占位符 `{name}` 未替换原样发往上游(设计文档 §8.3)
    for pm in &tool.params_mapping {
        if pm.required && matches!(arguments.get(&pm.name), None | Some(Value::Null)) {
            return DispatchOutcome::Error(JsonRpcError::new(
                id,
                error_code::INVALID_PARAMS,
                format!("缺少必填参数: {}", pm.name),
            ));
        }
    }

    crate::request_builder::RequestBuilder::build(mcp_ctx, tool, &arguments);
    DispatchOutcome::Forward
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::McpServiceRuntime;
    use std::sync::Arc;

    fn make_registry() -> McpRegistry {
        let tool = Arc::new(McpRouteMetaInfo {
            tool_name: "getPetById".to_string(),
            description: "查询宠物".to_string(),
            input_schema: crate::tools::ToolInputSchema::default(),
            method: http::Method::GET,
            uri: "/pet/{petId}".to_string(),
            params_mapping: vec![crate::tools::ParamMapping {
                name: "petId".to_string(),
                location: crate::tools::ParamLocation::Path,
                required: true,
            }],
            headers: vec![],
        });
        let svc = Arc::new(McpServiceRuntime {
            id: "petstore".to_string(),
            enabled: true,
            upstream: Some("petstore-service".to_string()),
            tools: vec![tool],
        });
        McpRegistry::new(vec![svc])
    }

    fn make_request(method: &str, params: Option<Value>) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(RequestId::Integer(1)),
            method: method.to_string(),
            params,
        }
    }

    #[test]
    fn initialize_returns_capabilities() {
        let registry = make_registry();
        let mut ctx = McpCtx::default();
        let req = make_request("initialize", None);
        match MethodDispatcher::dispatch(&registry, &mut ctx, &req) {
            DispatchOutcome::Response(resp) => {
                assert!(resp.result.get("protocolVersion").is_some());
                assert!(resp.result.get("serverInfo").is_some());
            }
            _ => panic!("initialize 应短路返回响应"),
        }
    }

    #[test]
    fn tools_list_returns_tools() {
        let registry = make_registry();
        let mut ctx = McpCtx {
            service_name: Some("petstore".to_string()),
            ..Default::default()
        };
        let req = make_request("tools/list", None);
        match MethodDispatcher::dispatch(&registry, &mut ctx, &req) {
            DispatchOutcome::Response(resp) => {
                let tools = resp.result.get("tools").unwrap().as_array().unwrap();
                assert_eq!(tools.len(), 1);
                assert_eq!(tools[0]["name"], "getPetById");
            }
            _ => panic!("tools/list 应短路返回响应"),
        }
    }

    #[test]
    fn tools_call_forwards_and_fills_ctx() {
        let registry = make_registry();
        let mut ctx = McpCtx {
            service_name: Some("petstore".to_string()),
            ..Default::default()
        };
        let req = make_request(
            "tools/call",
            Some(json!({ "name": "getPetById", "arguments": { "petId": 123 } })),
        );
        match MethodDispatcher::dispatch(&registry, &mut ctx, &req) {
            DispatchOutcome::Forward => {
                assert_eq!(ctx.invoked_tool.as_deref(), Some("getPetById"));
                assert_eq!(ctx.upstream_service.as_deref(), Some("petstore-service"));
                assert_eq!(ctx.rewritten_method, Some(http::Method::GET));
                assert_eq!(ctx.rewritten_uri.as_deref(), Some("/pet/123"));
            }
            _ => panic!("tools/call 应进入数据面转发"),
        }
    }

    #[test]
    fn unknown_method_returns_error() {
        let registry = make_registry();
        let mut ctx = McpCtx::default();
        let req = make_request("foo/bar", None);
        assert!(matches!(
            MethodDispatcher::dispatch(&registry, &mut ctx, &req),
            DispatchOutcome::Error(_)
        ));
    }

    #[test]
    fn aggregate_tools_call_finds_service_by_tool() {
        let registry = make_registry();
        let mut ctx = McpCtx::default(); // 聚合入口,service_name = None
        let req = make_request(
            "tools/call",
            Some(json!({ "name": "petstore_getPetById", "arguments": { "petId": 1 } })),
        );
        match MethodDispatcher::dispatch(&registry, &mut ctx, &req) {
            DispatchOutcome::Forward => {
                assert_eq!(ctx.upstream_service.as_deref(), Some("petstore-service"));
            }
            _ => panic!("聚合 tools/call 应按工具名反查到服务并转发"),
        }
    }

    #[test]
    fn initialize_negotiates_protocol_version() {
        let registry = make_registry();
        let mut ctx = McpCtx::default();
        // 客户端请求支持版本 -> 返回该版本
        let req = make_request(
            "initialize",
            Some(json!({ "protocolVersion": "2024-11-05" })),
        );
        match MethodDispatcher::dispatch(&registry, &mut ctx, &req) {
            DispatchOutcome::Response(resp) => {
                assert_eq!(resp.result["protocolVersion"], "2024-11-05");
            }
            _ => panic!("initialize 应短路返回响应"),
        }
        // 客户端请求不支持版本 -> 返回 LATEST(服务端最高)
        let req2 = make_request(
            "initialize",
            Some(json!({ "protocolVersion": "2099-01-01" })),
        );
        match MethodDispatcher::dispatch(&registry, &mut ctx, &req2) {
            DispatchOutcome::Response(resp) => {
                assert_eq!(resp.result["protocolVersion"], "2024-11-05");
            }
            _ => panic!("initialize 应短路返回响应"),
        }
    }

    #[test]
    fn tools_call_missing_required_returns_invalid_params() {
        // 回归问题 3:petId 为 path required 参数,缺失时应返回 INVALID_PARAMS,
        // 而非带未替换的 {petId} 占位符原样发往上游
        let registry = make_registry();
        let mut ctx = McpCtx {
            service_name: Some("petstore".to_string()),
            ..Default::default()
        };
        let req = make_request(
            "tools/call",
            Some(json!({ "name": "getPetById", "arguments": {} })),
        );
        match MethodDispatcher::dispatch(&registry, &mut ctx, &req) {
            DispatchOutcome::Error(err) => {
                assert_eq!(err.error.code, error_code::INVALID_PARAMS);
                assert!(err.error.message.contains("petId"));
            }
            _ => panic!("缺必填参数应返回 INVALID_PARAMS"),
        }
    }
}
