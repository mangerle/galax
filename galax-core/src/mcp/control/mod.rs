//! MCP 控制面处理模块:控制面短路响应、Accept/Batch/405/尺寸校验与 SSE GET 握手。

mod jsonrpc;
mod sse;

use crate::ProxyCtx;
use crate::proxy::metrics_labels::record_request;
use galax_mcp::McpRegistry;
use galax_plugin::{ShortCircuitHeader, ShortCircuitHeaders};
use http::HeaderValue;
use http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, ALLOW, VARY,
};
use pingora::Result;
use pingora::proxy::Session;
use std::sync::OnceLock;

/// JSON-RPC 方法白名单:仅这些方法按原样作为 Prometheus 标签,未知方法归并为 "other",
/// 防止客户端在请求体中构造任意 method 字符串导致指标基数无限膨胀。
const KNOWN_JSONRPC_METHODS: &[&str] = &[
    "initialize",
    "server/discover",
    "notifications/initialized",
    "ping",
    "tools/list",
    "tools/call",
    "resources/list",
    "resources/read",
    "resources/subscribe",
    "resources/unsubscribe",
    "prompts/list",
    "prompts/get",
    "completion/complete",
    "logging/setLevel",
];

/// MCP 指标 service 标签降基数:注册表中的服务 id 与聚合入口的固定标签
/// ("aggregate")保留原名,其余(客户端伪造路径段)统一归并为 "unknown"。
pub(super) fn metric_service_label(registry: &McpRegistry, name: &str) -> String {
    if name == "aggregate" || registry.get(name).is_some() {
        name.to_string()
    } else {
        "unknown".to_string()
    }
}

/// MCP 指标 method 标签降基数:白名单内保留原名,未知方法归并为 "other"。
pub(super) fn metric_method_label(method: &str) -> String {
    if KNOWN_JSONRPC_METHODS.contains(&method) {
        method.to_string()
    } else {
        "other".to_string()
    }
}

/// 从 query 串解析 `?session_id=` 参数。
///
/// SSE GET 断线重连(2024-11-05 规范)与 SSE POST 会话定位共用,
/// 防两处复制粘贴的实现漂移。
pub(super) fn session_id_from_query(session: &Session) -> Option<String> {
    session.req_header().uri.query().and_then(|q| {
        q.split('&').find_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            if parts.next() == Some("session_id") {
                parts.next().map(String::from)
            } else {
                None
            }
        })
    })
}

/// MCP 响应的 CORS 头(合并进既有自定义头)。
///
/// 浏览器跨域 MCP 客户端(Streamable HTTP over fetch/SSE)要求响应携带
/// `Access-Control-Allow-Origin`,否则整个响应(包括错误体)被浏览器拦截。
/// 短路路径不经 response_filter,CorsPlugin 的响应逻辑执行不到,必须在
/// MCP 相关路径直接附加。无凭证场景用 `*` + `Vary: Origin` 即可。
pub(crate) fn mcp_cors_headers(existing: Option<&[ShortCircuitHeader]>) -> ShortCircuitHeaders {
    static DEFAULT_MCP_CORS: OnceLock<ShortCircuitHeaders> = OnceLock::new();
    match existing {
        None | Some([]) => DEFAULT_MCP_CORS
            .get_or_init(|| {
                vec![
                    (ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*")),
                    (VARY, HeaderValue::from_static("Origin")),
                ]
                .into()
            })
            .clone(),
        Some(slice) => {
            let mut headers = Vec::with_capacity(slice.len() + 2);
            headers.extend(slice.iter().cloned());
            if !headers
                .iter()
                .any(|(k, _)| *k == ACCESS_CONTROL_ALLOW_ORIGIN)
            {
                headers.push((ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*")));
            }
            if !headers.iter().any(|(k, _)| *k == VARY) {
                headers.push((VARY, HeaderValue::from_static("Origin")));
            }
            headers.into()
        }
    }
}

/// MCP 控制面短路统一入口:附加 CORS 头后走共享短路路径。
///
/// 顺带补记 REQUESTS 指标:short_circuited 使 handle_logging 跳过计数,
/// 短路点不自记则 MCP 控制面流量(404/406/413/405/503/控制面响应)在
/// REQUESTS 中完全不可见——监控盲区(SSE GET 长连接在其自身路径手动
/// 计数且跳过本入口,不重复)。
pub(super) async fn respond_mcp_short_circuit(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    status: u16,
    body: impl Into<bytes::Bytes>,
    headers: Option<ShortCircuitHeaders>,
) -> Result<bool> {
    let headers = mcp_cors_headers(headers.as_deref());
    ctx.plugin.mark_short_circuit(status, Some("MCP"), None);
    // 控制面请求在 request_filter 阶段短路,此时 method 未改写,直接取原始值
    let method = session.req_header().method.as_str();
    record_request(&ctx.metrics, ctx.route_id(), method, status);
    crate::respond_short_circuit(session, status, body, Some(&headers)).await?;
    Ok(true)
}

/// SSE 会话数达上限时的 503 短路(新建会话失败路径共用)。
///
/// 上限常量由 galax-mcp 导出,文案不得另写死一份(改上限会漏改)。
pub(super) async fn respond_session_limit(
    session: &mut Session,
    ctx: &mut ProxyCtx,
) -> Result<bool> {
    log::warn!(
        "SSE 会话数已达上限 {},拒绝新建连接并返回 503",
        galax_mcp::MAX_SSE_SESSIONS
    );
    let msg = format!(
        "SSE 会话数达到上限 ({}),请稍后重试",
        galax_mcp::MAX_SSE_SESSIONS
    );
    let err = crate::GatewayErrorResponse::new_json(None, "Service Unavailable", &msg);
    respond_mcp_short_circuit(session, ctx, 503, err, None).await
}

pub struct McpControlPlane;

impl McpControlPlane {
    /// 统一处理 MCP 请求的分流、校验与控制面短路。
    pub async fn handle_mcp_request(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> Result<bool> {
        // 优先消费路由阶段同代际快照预匹配的端点与快照句柄；若绕过路由阶段直接进入
        // （例如单元测试），则按需执行单次加载并匹配，保证始终来自同一个不可变快照。
        let (mcp, endpoint) = match ctx.take_mcp_dispatch() {
            Some(cached) => cached,
            None => {
                let mcp = gateway.state.load().mcp.clone();
                let endpoint = mcp.match_endpoint(session.req_header().uri.path());
                (mcp, endpoint)
            }
        };
        let mcp_registry = mcp.registry();
        let session_registry = gateway.session_registry();

        let service_name = match &endpoint {
            galax_mcp::EndpointMatch::StreamableHttp { service_name }
            | galax_mcp::EndpointMatch::Sse { service_name }
            | galax_mcp::EndpointMatch::Messages { service_name } => service_name.clone(),
            galax_mcp::EndpointMatch::NoMatch => {
                let err =
                    crate::GatewayErrorResponse::new_json(None, "Not Found", "MCP 端点不匹配");
                return respond_mcp_short_circuit(session, ctx, 404, err, None).await;
            }
        };

        // 校验 MCP 服务存在性:路径命中但服务不存在/已禁用时直接 404,与
        // NoMatch 分支语义一致(否则 GET /mcp-servers/nonexistent/sse 会
        // 成功创建 SSE 会话,空转等待事件)。必须在建会话与读请求体之前拦截,
        // 不存在的服务不会产生会话/资源泄漏。
        if let Some(name) = &service_name
            && mcp_registry.get(name).is_none()
        {
            let err = crate::GatewayErrorResponse::new_json(
                None,
                "Not Found",
                &format!("MCP 服务不存在或已禁用: {name}"),
            );
            return respond_mcp_short_circuit(session, ctx, 404, err, None).await;
        }

        let method = session.req_header().method.clone();
        match (method, &endpoint) {
            (http::Method::POST, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                Self::handle_streamable_post(
                    gateway,
                    session,
                    ctx,
                    mcp_registry,
                    service_name,
                    mcp.clone(),
                )
                .await
            }
            (http::Method::GET, galax_mcp::EndpointMatch::Sse { .. }) => {
                Self::handle_sse_get(
                    session,
                    ctx,
                    &session_registry,
                    mcp.path_prefix(),
                    mcp.sse_endpoint_mode(),
                    service_name,
                    gateway.shutdown_token(),
                )
                .await
            }
            (http::Method::POST, galax_mcp::EndpointMatch::Sse { .. })
            | (http::Method::POST, galax_mcp::EndpointMatch::Messages { .. }) => {
                Self::handle_sse_post(
                    gateway,
                    session,
                    ctx,
                    mcp_registry,
                    &session_registry,
                    service_name,
                    mcp.clone(),
                )
                .await
            }
            (http::Method::OPTIONS, _) => {
                // CORS 预检:405 分支广告的 Allow 头含 OPTIONS,若 OPTIONS 本身
                // 返回 405,浏览器端 MCP 客户端(fetch/SSE)的预检必然失败,
                // 网关对浏览器生态不可用。返回 200 + CORS 头(与共享短路路径
                // 一致;规范的 204 需绕过 respond_short_circuit 的 body 写入)。
                static PREFLIGHT_HEADERS: OnceLock<ShortCircuitHeaders> = OnceLock::new();
                let headers = PREFLIGHT_HEADERS
                    .get_or_init(|| {
                        vec![
                            (ALLOW, HeaderValue::from_static("POST, OPTIONS")),
                            (
                                ACCESS_CONTROL_ALLOW_METHODS,
                                HeaderValue::from_static("POST, OPTIONS"),
                            ),
                            (
                                ACCESS_CONTROL_ALLOW_HEADERS,
                                HeaderValue::from_static("mcp-session-id, accept, content-type"),
                            ),
                            (ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400")),
                        ]
                        .into()
                    })
                    .clone();
                respond_mcp_short_circuit(session, ctx, 200, bytes::Bytes::new(), Some(headers))
                    .await
            }
            (http::Method::GET, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                // 按设计文档 §3.13: Streamable HTTP GET 端点返回 405 Method Not Allowed
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Method Not Allowed",
                    "Streamable HTTP 主端点仅支持 POST。建立 SSE 长连接请访问 /mcp-servers/{service}/sse",
                );
                static ALLOW_HEADERS: OnceLock<ShortCircuitHeaders> = OnceLock::new();
                let headers = ALLOW_HEADERS
                    .get_or_init(|| vec![(ALLOW, HeaderValue::from_static("POST, OPTIONS"))].into())
                    .clone();
                // 与其他短路分支一致:标记 short_circuited,使 handle_logging 不再按
                // 上游状态记录该请求(否则指标中该 405 请求状态记为 0)。
                respond_mcp_short_circuit(session, ctx, 405, err, Some(headers)).await
            }
            _ => {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Method Not Allowed",
                    "该 MCP 端点不支持此 HTTP 方法",
                );
                respond_mcp_short_circuit(session, ctx, 405, err, None).await
            }
        }
    }
}
