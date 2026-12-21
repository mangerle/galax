//! MCP 控制面处理模块:控制面短路响应、Accept/Batch/405/尺寸校验与 SSE GET 握手。

mod jsonrpc;
mod sse;

use crate::ProxyCtx;
use crate::proxy::metrics_labels::record_request_for_ctx;
use crate::proxy::short_circuit::respond_decorated_short_circuit;
use galax_mcp::{McpGatewaySnapshot, McpRegistry, SessionRegistry};
use galax_plugin::ShortCircuitHeaders;
use http::HeaderValue;
use http::header::ALLOW;
use pingora::Result;
use pingora::proxy::Session;
use std::sync::{Arc, OnceLock};

/// 单次 MCP 控制面端点分派所需的共享上下文参数对象，避免在传输层处理函数之间平铺过长参数列表。
pub(super) struct McpDispatchContext<'a> {
    pub(super) gateway: &'a crate::ProxyEngine,
    pub(super) mcp: Arc<McpGatewaySnapshot>,
    pub(super) session_registry: Arc<SessionRegistry>,
    pub(super) service_name: Option<String>,
}

/// MCP 指标 service 标签降基数:注册表中的服务 id 与聚合入口的固定标签
/// ("aggregate")保留原名,其余(客户端伪造路径段)统一归并为 "unknown"。
pub(super) fn metric_service_label<'a>(registry: &McpRegistry, name: &'a str) -> &'a str {
    if name == "aggregate" || registry.get(name).is_some() {
        name
    } else {
        "unknown"
    }
}

/// MCP 指标 method 标签降基数:协议白名单内保留原名,未知方法归并为 "other"。
pub(super) fn metric_method_label(method: &str) -> &'static str {
    galax_mcp::protocol::known_method_label(method).unwrap_or("other")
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

/// MCP 控制面短路统一入口：交由路由本地响应插件（如 Cors）统一装饰后写出。
///
/// 设计原理：控制面响应不走上游 `response_filter`，但也不能绕过路由配置的
/// CORS 白名单硬编码 `*`。复用共享本地响应装饰链路，使跨域策略完全由路由
/// 挂载的 `Cors` 插件决定。
///
/// 顺带补记 REQUESTS 指标:控制面响应由 `RequestLifecycle::LocalResponded` 标记为
/// 网关自管本地响应，`handle_logging` 会跳过重复计数，因此短路点必须自行记账，
/// 否则 MCP 控制面流量(404/406/413/405/503/控制面响应)在 REQUESTS 中完全不可见
/// ——监控盲区(SSE GET 长连接在其自身路径手动计数且跳过本入口,不重复)。
pub(super) async fn respond_mcp_short_circuit(
    metrics: &crate::metrics::GatewayMetrics,
    session: &mut Session,
    ctx: &mut ProxyCtx,
    status: u16,
    body: impl Into<bytes::Bytes>,
    headers: Option<ShortCircuitHeaders>,
) -> Result<bool> {
    ctx.mark_local_responded("MCP", status, false);
    // 控制面请求在 request_filter 阶段短路,此时 method 未改写,直接取原始值
    let method = session.req_header().method.as_str();
    record_request_for_ctx(metrics, ctx, method, status);
    respond_decorated_short_circuit(session, ctx, status, body, headers.as_deref()).await?;
    Ok(true)
}

/// SSE 会话数达上限时的 503 短路(新建会话失败路径共用)。
///
/// 上限常量由 galax-mcp 导出,文案不得另写死一份(改上限会漏改)。
pub(super) async fn respond_session_limit(
    metrics: &crate::metrics::GatewayMetrics,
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
    respond_mcp_short_circuit(metrics, session, ctx, 503, err, None).await
}

pub struct McpControlPlane;

impl McpControlPlane {
    /// 统一处理 MCP 请求的分流、校验与控制面短路。
    pub async fn handle_mcp_request(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> Result<bool> {
        // 优先复用请求入口锚定的同代际快照，避免热重载瞬间跨代际读到不一致的路由与 MCP 注册表；
        // 仅在测试直接调用无锚定上下文时回落全局快照。
        let (mcp, session_registry) = match ctx.generation.as_ref() {
            Some(gen_state) => (
                gen_state.mcp().clone(),
                gen_state.runtime().session_registry.clone(),
            ),
            None => {
                let state = gateway.state.load();
                (
                    state.mcp().clone(),
                    state.runtime().session_registry.clone(),
                )
            }
        };
        let endpoint = mcp.match_endpoint(session.req_header().uri.path());
        let mcp_registry = mcp.registry();

        let service_name = match &endpoint {
            galax_mcp::EndpointMatch::StreamableHttp { service_name }
            | galax_mcp::EndpointMatch::Sse { service_name }
            | galax_mcp::EndpointMatch::Messages { service_name } => service_name.clone(),
            galax_mcp::EndpointMatch::NoMatch => {
                let err =
                    crate::GatewayErrorResponse::new_json(None, "Not Found", "MCP 端点不匹配");
                return respond_mcp_short_circuit(
                    &gateway.resources.metrics,
                    session,
                    ctx,
                    404,
                    err,
                    None,
                )
                .await;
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
            return respond_mcp_short_circuit(
                &gateway.resources.metrics,
                session,
                ctx,
                404,
                err,
                None,
            )
            .await;
        }

        let method = session.req_header().method.clone();
        let dispatch = McpDispatchContext {
            gateway,
            mcp: mcp.clone(),
            session_registry,
            service_name,
        };
        match (method, &endpoint) {
            (http::Method::POST, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                Self::handle_streamable_post(session, ctx, dispatch).await
            }
            (http::Method::GET, galax_mcp::EndpointMatch::Sse { .. }) => {
                Self::handle_sse_get(session, ctx, dispatch).await
            }
            (http::Method::POST, galax_mcp::EndpointMatch::Sse { .. })
            | (http::Method::POST, galax_mcp::EndpointMatch::Messages { .. }) => {
                Self::handle_sse_post(session, ctx, dispatch).await
            }
            (http::Method::OPTIONS, _) => {
                // 路由挂载 Cors 插件时，带 Access-Control-Request-Method 的预检
                // 已在 request_filter 阶段由 Cors 插件短路；此处仅处理不带预检语义的
                // OPTIONS，返回允许方法并交由本地响应插件统一决定跨域头。
                static OPTIONS_HEADERS: OnceLock<ShortCircuitHeaders> = OnceLock::new();
                let headers = OPTIONS_HEADERS
                    .get_or_init(|| vec![(ALLOW, HeaderValue::from_static("POST, OPTIONS"))].into())
                    .clone();
                respond_mcp_short_circuit(
                    &gateway.resources.metrics,
                    session,
                    ctx,
                    200,
                    bytes::Bytes::new(),
                    Some(headers),
                )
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
                respond_mcp_short_circuit(
                    &gateway.resources.metrics,
                    session,
                    ctx,
                    405,
                    err,
                    Some(headers),
                )
                .await
            }
            _ => {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Method Not Allowed",
                    "该 MCP 端点不支持此 HTTP 方法",
                );
                respond_mcp_short_circuit(&gateway.resources.metrics, session, ctx, 405, err, None)
                    .await
            }
        }
    }
}
