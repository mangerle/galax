use super::*;
use crate::openapi::ParsedToolPair;
use crate::service::McpServiceRuntime;
use crate::tools::McpRouteMetaInfo;
use std::sync::Arc;

fn make_registry() -> McpRegistry {
    let meta = McpRouteMetaInfo {
        tool_name: "getPetById".to_string(),
        description: "查询宠物".to_string(),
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
    let p_tool = rmcp::model::Tool::new("getPetById", "查询宠物", Arc::new(serde_json::Map::new()));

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
    // 回归:Streamable 传输无/未知版本时须回最新带 initialize 握手的版本(2025-11-25);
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
                assert_eq!(
                    resp.result["protocolVersion"],
                    ProtocolVersion::LATEST_WITH_INITIALIZE.as_str()
                );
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
fn dispatch_server_discover_returns_2026_spec_and_cache_hints() {
    let reg = make_registry();
    let mut ctx = McpCtx::default();
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(RequestId::Integer(1)),
        method: "server/discover".to_string(),
        params: None,
        has_id: true,
    };
    match MethodDispatcher::dispatch(&reg, &mut ctx, &req) {
        DispatchOutcome::Response(resp) => {
            let versions = resp.result["supportedVersions"].as_array().unwrap();
            assert!(versions.iter().any(|v| v == "2026-07-28"));
            assert_eq!(resp.result["cacheScope"], "public");
            assert_eq!(resp.result["ttlMs"], 60_000);
            assert_eq!(resp.result["capabilities"]["tools"]["listChanged"], true);
            assert_eq!(
                resp.result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
                "galax-mcp"
            );
        }
        _ => panic!("server/discover 应返回 Response"),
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
        DispatchOutcome::ToolsList(page) => {
            assert_eq!(page.page_len(), 100);
            assert_eq!(page.next_cursor(), Some("100"));
            let val: serde_json::Value = serde_json::to_value(&page).unwrap();
            let tools = val["result"]["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 100);
            assert_eq!(val["result"]["nextCursor"], "100");
        }
        _ => panic!("第一页应返回 ToolsList"),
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
        DispatchOutcome::ToolsList(page) => {
            assert_eq!(page.page_len(), 5);
            assert_eq!(page.next_cursor(), None);
            let val: serde_json::Value = serde_json::to_value(&page).unwrap();
            let tools = val["result"]["tools"].as_array().unwrap();
            assert_eq!(tools.len(), 5);
            assert!(val["result"].get("nextCursor").is_none());
        }
        _ => panic!("第二页应返回 ToolsList"),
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
fn dispatch_tools_call_invalid_path_parameter_returns_invalid_params() {
    let reg = make_registry();
    let mut ctx = McpCtx::default();
    let req = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        id: Some(RequestId::Integer(1)),
        method: "tools/call".to_string(),
        params: Some(json!({
            "name": "getPetById",
            "arguments": { "petId": ".." }
        })),
        has_id: true,
    };

    match MethodDispatcher::dispatch(&reg, &mut ctx, &req) {
        DispatchOutcome::Error(err) => {
            assert_eq!(err.error.code, error_code::INVALID_PARAMS);
        }
        _ => panic!("非法路径参数应返回 Invalid Params"),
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
