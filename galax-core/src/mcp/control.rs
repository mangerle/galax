//! MCP 控制面处理模块:控制面短路响应、Accept/Batch/405/尺寸校验与 SSE GET 握手。

use crate::GatewayCtx;
use crate::proxy::timeout::record_request;
use bytes::Bytes;
use galax_mcp::{DispatchOutcome, McpRegistry, MethodDispatcher, SessionRegistry, SseEvent};
use pingora::Result;
use pingora::proxy::Session;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// JSON-RPC 方法白名单:仅这些方法按原样作为 Prometheus 标签,未知方法归并为 "other",
/// 防止客户端在请求体中构造任意 method 字符串导致指标基数无限膨胀。
const KNOWN_JSONRPC_METHODS: &[&str] = &[
    "initialize",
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
    "completions/complete",
    "logging/setLevel",
];

/// MCP 指标 service 标签降基数:注册表中的服务 id 与聚合入口的固定标签
/// ("aggregate")保留原名,其余(客户端伪造路径段)统一归并为 "unknown"。
fn metric_service_label(registry: &McpRegistry, name: &str) -> String {
    if name == "aggregate" || registry.get(name).is_some() {
        name.to_string()
    } else {
        "unknown".to_string()
    }
}

/// MCP 指标 method 标签降基数:白名单内保留原名,未知方法归并为 "other"。
fn metric_method_label(method: &str) -> String {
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
fn session_id_from_query(session: &Session) -> Option<String> {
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
pub(crate) fn mcp_cors_headers(existing: Option<Vec<(String, String)>>) -> Vec<(String, String)> {
    let mut headers = existing.unwrap_or_default();
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("Access-Control-Allow-Origin"))
    {
        headers.push(("Access-Control-Allow-Origin".to_string(), "*".to_string()));
    }
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("Vary")) {
        headers.push(("Vary".to_string(), "Origin".to_string()));
    }
    headers
}

/// MCP 控制面短路统一入口:附加 CORS 头后走共享短路路径。
///
/// 顺带补记 REQUESTS 指标:short_circuited 使 handle_logging 跳过计数,
/// 短路点不自记则 MCP 控制面流量(404/406/413/405/503/控制面响应)在
/// REQUESTS 中完全不可见——监控盲区(SSE GET 长连接在其自身路径手动
/// 计数且跳过本入口,不重复)。
async fn respond_mcp_short_circuit(
    session: &mut Session,
    ctx: &mut GatewayCtx,
    status: u16,
    body: &str,
    headers: Option<Vec<(String, String)>>,
) -> Result<bool> {
    let headers = mcp_cors_headers(headers);
    ctx.mark_short_circuit(status, Some("MCP"), None);
    // 控制面请求在 request_filter 阶段短路,此时 method 未改写,直接取原始值
    let method = session.req_header().method.as_str();
    record_request(ctx.route_id(), method, status);
    let _ = crate::respond_short_circuit(session, status, body, Some(headers)).await;
    Ok(true)
}

/// SSE 会话数达上限时的 503 短路(新建会话失败路径共用)。
///
/// 上限常量由 galax-mcp 导出,文案不得另写死一份(改上限会漏改)。
async fn respond_session_limit(session: &mut Session, ctx: &mut GatewayCtx) -> Result<bool> {
    log::warn!(
        "SSE 会话数已达上限 {},拒绝新建连接并返回 503",
        galax_mcp::MAX_SSE_SESSIONS
    );
    let msg = format!(
        "SSE 会话数达到上限 ({}),请稍后重试",
        galax_mcp::MAX_SSE_SESSIONS
    );
    let err = crate::GatewayErrorResponse::new_json(None, "Service Unavailable", &msg);
    respond_mcp_short_circuit(session, ctx, 503, &err, None).await
}

pub struct McpControlPlane;

impl McpControlPlane {
    /// 统一处理 MCP 请求的分流、校验与控制面短路。
    pub async fn handle_mcp_request(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> Result<bool> {
        // 单次快照:custom_paths、mcp_registry、path_prefix 与 sse_endpoint_mode 全部取自同一 state,
        // 彻底消除热更新窗口期内的快照撕裂；custom_paths 为构建期预计算，免去每请求克隆。
        let state = gateway.state.load();
        let mcp_registry = state.mcp_registry.clone();
        let custom_paths = state.mcp_custom_paths.clone();
        let prefix = state.mcp_path_prefix.clone();
        let mode = state.mcp_sse_endpoint_mode;
        drop(state);
        let session_registry = gateway.session_registry.clone();

        let path = session.req_header().uri.path().to_string();
        let method = session.req_header().method.clone();

        let endpoint = galax_mcp::match_endpoint_custom(&path, &prefix, &custom_paths);

        let service_name = match &endpoint {
            galax_mcp::EndpointMatch::StreamableHttp { service_name }
            | galax_mcp::EndpointMatch::Sse { service_name }
            | galax_mcp::EndpointMatch::Messages { service_name } => service_name.clone(),
            galax_mcp::EndpointMatch::NoMatch => {
                let err =
                    crate::GatewayErrorResponse::new_json(None, "Not Found", "MCP 端点不匹配");
                return respond_mcp_short_circuit(session, ctx, 404, &err, None).await;
            }
        };

        // 校验 MCP 服务存在性:路径命中但服务不存在/已禁用时直接 404,与
        // NoMatch 分支语义一致(否则 GET /mcp-servers/nonexistent/sse 会
        // 成功创建 SSE 会话,空转等待事件)。必须在建会话与读请求体之前拦截,
        // 不存在的服务不会产生会话/资源泄漏。
        if let Some(name) = &service_name {
            if mcp_registry.get(name).is_none() {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Not Found",
                    &format!("MCP 服务不存在或已禁用: {name}"),
                );
                return respond_mcp_short_circuit(session, ctx, 404, &err, None).await;
            }
        }

        match (method, &endpoint) {
            (http::Method::POST, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                Self::handle_streamable_post(gateway, session, ctx, &mcp_registry, service_name)
                    .await
            }
            (http::Method::GET, galax_mcp::EndpointMatch::Sse { .. }) => {
                Self::handle_sse_get(
                    session,
                    ctx,
                    &session_registry,
                    &prefix,
                    mode,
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
                    &mcp_registry,
                    &session_registry,
                    service_name,
                )
                .await
            }
            (http::Method::OPTIONS, _) => {
                // CORS 预检:405 分支广告的 Allow 头含 OPTIONS,若 OPTIONS 本身
                // 返回 405,浏览器端 MCP 客户端(fetch/SSE)的预检必然失败,
                // 网关对浏览器生态不可用。返回 200 + CORS 头(与共享短路路径
                // 一致;规范的 204 需绕过 respond_short_circuit 的 body 写入)。
                let headers = vec![
                    ("Allow".to_string(), "POST, OPTIONS".to_string()),
                    (
                        "Access-Control-Allow-Methods".to_string(),
                        "POST, OPTIONS".to_string(),
                    ),
                    (
                        "Access-Control-Allow-Headers".to_string(),
                        "mcp-session-id, accept, content-type".to_string(),
                    ),
                    ("Access-Control-Max-Age".to_string(), "86400".to_string()),
                ];
                respond_mcp_short_circuit(session, ctx, 200, "", Some(headers)).await
            }
            (http::Method::GET, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                // 按设计文档 §3.13: Streamable HTTP GET 端点返回 405 Method Not Allowed
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Method Not Allowed",
                    "Streamable HTTP 主端点仅支持 POST。建立 SSE 长连接请访问 /mcp-servers/{service}/sse",
                );
                let headers = vec![("Allow".to_string(), "POST, OPTIONS".to_string())];
                // 与其他短路分支一致:标记 short_circuited,使 handle_logging 不再按
                // 上游状态记录该请求(否则指标中该 405 请求状态记为 0)。
                respond_mcp_short_circuit(session, ctx, 405, &err, Some(headers)).await
            }
            _ => {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Method Not Allowed",
                    "该 MCP 端点不支持此 HTTP 方法",
                );
                respond_mcp_short_circuit(session, ctx, 405, &err, None).await
            }
        }
    }

    /// Streamable HTTP POST 处理
    async fn handle_streamable_post(
        _gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        mcp_registry: &McpRegistry,
        service_name: Option<String>,
    ) -> Result<bool> {
        // §3.14 Accept 校验
        if let Some(accept) = session
            .req_header()
            .headers
            .get("accept")
            .and_then(|v| v.to_str().ok())
        {
            // 按逗号拆分为媒体范围,逐个取主类型(去参数)做精确匹配:
            // 旧的子串 contains 会把 application/json-patch+json 误判为可接受
            // (它不含 JSON 响应),也会漏掉 application/* 这类合法通配。
            let acceptable = accept.split(',').any(|range| {
                let media_type = range.split(';').next().unwrap_or_default().trim();
                matches!(
                    media_type,
                    "*/*" | "application/*" | "text/*" | "application/json" | "text/event-stream"
                )
            });
            if !acceptable {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Not Acceptable",
                    "Accept 头必须包含 application/json 或 text/event-stream",
                );
                return respond_mcp_short_circuit(session, ctx, 406, &err, None).await;
            }
        }

        // 解析 Session-Id Header / Query
        //
        // 注意:Streamable 路径是**无状态**实现——本网关从不在此路径创建会话,
        // 响应也从不返回 Mcp-Session-Id 头(会话注册表只服务于 SSE GET/POST)。
        // 客户端按 2025-03-26 规范携带 session-id 复用会话时,校验存在性必然
        // 404(死代码),因此直接忽略请求携带的 session_id,按无状态处理。
        let session_id = session
            .req_header()
            .headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from);

        let (request, mut state) =
            match Self::read_jsonrpc(session, ctx, service_name, session_id).await? {
                Some(v) => v,
                None => return Ok(true),
            };
        state.transport_mode = galax_mcp::TransportMode::Streamable;

        let outcome = MethodDispatcher::dispatch(mcp_registry, &mut state, &request);
        // service/method 标签经白名单降基数,详见 metric_service_label/metric_method_label
        let svc_label = metric_service_label(
            mcp_registry,
            state.service_name.as_deref().unwrap_or("aggregate"),
        );
        let method_label = metric_method_label(&request.method);
        crate::metrics::MCP_REQUESTS
            .with_label_values(&[&svc_label, &method_label, "streamable"])
            .inc();

        match outcome {
            DispatchOutcome::Response(resp) => {
                Self::respond_jsonrpc(session, ctx, &resp, 200).await
            }
            DispatchOutcome::Error(err) => Self::respond_jsonrpc(session, ctx, &err, 200).await,
            DispatchOutcome::Accepted => Self::respond_accepted(session, ctx).await,
            DispatchOutcome::Forward => {
                Self::forward_with_body_guard(session, ctx, state, None).await
            }
        }
    }

    /// SSE GET 处理
    async fn handle_sse_get(
        session: &mut Session,
        ctx: &mut GatewayCtx,
        session_registry: &Arc<SessionRegistry>,
        prefix: &str,
        mode: galax_mcp::SseEndpointMode,
        service_name: Option<String>,
        shutdown: CancellationToken,
    ) -> Result<bool> {
        // 2024-11-05 SSE 规范:客户端断线重连时携带 ?session_id= 复用既有会话,
        // 服务端应复用其事件通道而非重新分配(否则重连后已推送事件与后续
        // POST 的会话关联全部断裂)。解析与 handle_sse_post 共用同一 helper。
        let reconnect_sid = session_id_from_query(session);

        // 复用成功:会话仍存在,接管其出站通道(不 create、不重复计数、
        // 不再下发 endpoint 事件);复用失败(会话不存在/已断开清理)按原逻辑新建。
        let (session_id, mut rx, generation, reused) = match reconnect_sid {
            Some(sid) => match session_registry.take_out_rx(&sid) {
                Some((rx, generation)) => (sid, rx, generation, true),
                None => match session_registry.create() {
                    Some((sid, rx)) => (sid, rx, 0, false),
                    None => return respond_session_limit(session, ctx).await,
                },
            },
            None => match session_registry.create() {
                Some((sid, rx)) => (sid, rx, 0, false),
                None => return respond_session_limit(session, ctx).await,
            },
        };
        // 关键修复:会话确立后立即创建 RAII Guard,若后续 write 失败 ? 退出也能
        // 自动清理 DashMap 与 forwarder;重连接管时旧连接的 Guard 因代数不匹配
        // 无法误删本会话(见 SseSessionGuard::drop)。
        let _guard = super::session::SseSessionGuard::new(
            session_registry.clone(),
            session_id.clone(),
            generation,
            reused,
        );

        // 长连接标记:SSE GET 生命周期最长 30 分钟,logging 阶段据此跳过
        // REQUEST_DURATION 直方图(连接时长会全部落进 +Inf 桶,扭曲统计)。
        ctx.is_long_connection = true;

        let mut header = pingora::http::ResponseHeader::build(200, Some(16))
            .map_err(|_| pingora::Error::new_str("HeaderBuildError"))?;
        header.insert_header("Content-Type", "text/event-stream")?;
        header.insert_header("Cache-Control", "no-cache")?;
        header.insert_header("Connection", "keep-alive")?;
        header.insert_header("X-Accel-Buffering", "no")?;
        // 跨域 SSE 客户端要求响应带 ACAO,否则浏览器拦截事件流
        header.insert_header("Access-Control-Allow-Origin", "*")?;
        header.insert_header("Vary", "Origin")?;
        session
            .write_response_header(Box::new(header), false)
            .await?;

        // 仅首次建连下发 endpoint 事件:重连复用会话时客户端已持有该会话的
        // endpoint(含 session_id),重复下发会使客户端误以为会话被重置。
        if !reused {
            let message_endpoint = galax_mcp::transport::sse::build_message_endpoint(
                prefix,
                service_name.as_deref(),
                &session_id,
                mode,
            );
            let endpoint_event = SseEvent::new_event(&session_id, "endpoint", &message_endpoint);
            session
                .write_response_body(Some(Bytes::from(endpoint_event.to_bytes())), false)
                .await?;
        }

        ctx.mark_short_circuit(200, Some("MCP"), None);

        // SSE 长连接建立成功,手动计入请求指标(short_circuited 使 logging 跳过
        // REQUESTS 计数,不补记则连接建立完全不可见——监控双重盲区)。
        // 重连复用不重复计数:同一会话断线重连不应被计为两笔新连接。
        if !reused {
            record_request(ctx.route_id(), "GET", 200);
        }

        let ping_interval = Duration::from_secs(15);
        let idle_timeout = Duration::from_secs(1800);
        let mut last_active = Instant::now();

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    log::info!("MCP SSE 长连接收到网关停机信号，优雅关闭 [session={}]", session_id);
                    break;
                }
                ev = rx.recv() => {
                    match ev {
                        Some(ev) => {
                            last_active = Instant::now();
                            if session.write_response_body(Some(Bytes::from(ev.to_bytes())), false).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = tokio::time::sleep(ping_interval) => {
                    let elapsed = last_active.elapsed();
                    if elapsed >= idle_timeout {
                        // debug 而非 info:高并发 SSE 场景下断连日志会刷屏
                        log::debug!("SSE 会话 [id={session_id}] 超过 30 分钟无业务数据交互，已自动关闭连接并清理资源");
                        break;
                    }
                    // 仅当确实空闲(15s 内无业务事件)才发保活帧:事件频繁流动时连接
                    // 本就活跃,空刷 :ping 是浪费(旧实现无脑每 15s 写一帧)。
                    if elapsed >= ping_interval {
                        // 保活使用 SSE 标准注释帧 (: ping\r\n\r\n),避免触发客户端
                        // onmessage 造成 JSON 解析报错
                        let ping = SseEvent::new_comment(&session_id, "ping");
                        if session
                            .write_response_body(Some(Bytes::from(ping.to_bytes())), false)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }

        let _ = session.write_response_body(None, true).await;
        Ok(true)
    }

    /// SSE POST 处理
    async fn handle_sse_post(
        _gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        mcp_registry: &McpRegistry,
        session_registry: &Arc<SessionRegistry>,
        service_name: Option<String>,
    ) -> Result<bool> {
        let session_id = session
            .req_header()
            .headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from)
            .or_else(|| session_id_from_query(session));

        let sid = match session_id {
            Some(id) => id,
            None => {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Bad Request",
                    "SSE POST 请求缺少 ?session_id= 参数",
                );
                return respond_mcp_short_circuit(session, ctx, 400, &err, None).await;
            }
        };

        if session_registry.get(&sid).is_none() {
            let err = crate::GatewayErrorResponse::new_json(
                None,
                "NotFound",
                &format!("SSE 会话不存在或已断开: {sid}"),
            );
            return respond_mcp_short_circuit(session, ctx, 404, &err, None).await;
        }

        let (request, mut state) =
            match Self::read_jsonrpc(session, ctx, service_name, Some(sid.clone())).await? {
                Some(v) => v,
                None => return Ok(true),
            };
        state.transport_mode = galax_mcp::TransportMode::Sse;

        let outcome = MethodDispatcher::dispatch(mcp_registry, &mut state, &request);
        // service/method 标签经白名单降基数,详见 metric_service_label/metric_method_label
        let svc_label = metric_service_label(
            mcp_registry,
            state.service_name.as_deref().unwrap_or("aggregate"),
        );
        let method_label = metric_method_label(&request.method);
        crate::metrics::MCP_REQUESTS
            .with_label_values(&[&svc_label, &method_label, "sse"])
            .inc();

        match outcome {
            DispatchOutcome::Response(resp) => {
                Self::respond_sse(session, ctx, session_registry, &sid, &resp).await
            }
            DispatchOutcome::Error(err) => {
                Self::respond_sse(session, ctx, session_registry, &sid, &err).await
            }
            DispatchOutcome::Accepted => Self::respond_accepted(session, ctx).await,
            DispatchOutcome::Forward => {
                // SSE 传输:超限错误经会话通道推送(见 forward_with_body_guard 的
                // sse_channel 参数),与 SSE 下其他 Forward 错误同语义
                Self::forward_with_body_guard(
                    session,
                    ctx,
                    state,
                    Some((session_registry, sid.as_str())),
                )
                .await
            }
        }
    }

    /// 序列化 JSON-RPC payload 为 body 并短路(Streamable 用)。
    async fn respond_jsonrpc<T: serde::Serialize>(
        session: &mut Session,
        ctx: &mut GatewayCtx,
        payload: &T,
        status: u16,
    ) -> Result<bool> {
        let body = serde_json::to_string(payload).unwrap_or_default();
        respond_mcp_short_circuit(session, ctx, status, &body, None).await
    }

    /// 经 SSE 通道推送 payload 并短路 202(SSE 用)。
    async fn respond_sse<T: serde::Serialize>(
        session: &mut Session,
        ctx: &mut GatewayCtx,
        session_registry: &SessionRegistry,
        sid: &str,
        payload: &T,
    ) -> Result<bool> {
        if !session_registry.push_message(sid, payload) {
            // 慢读客户端背压导致 tools/call 响应被丢弃:客户端将永久等不到结果,
            // 必须累计指标供告警,不能只靠日志。
            crate::metrics::MCP_SSE_DROPPED.inc();
        }
        respond_mcp_short_circuit(session, ctx, 202, "", None).await
    }

    /// 通知类请求短路 202(两种传输共用)。
    async fn respond_accepted(session: &mut Session, ctx: &mut GatewayCtx) -> Result<bool> {
        respond_mcp_short_circuit(session, ctx, 202, "", None).await
    }

    /// 将 tools/call 分发产出的改写结果写回请求行并挂载协议状态,返回 Forward(不短路)。
    ///
    /// Streamable POST 与 SSE POST 的 Forward 分支共用:把 dispatcher 产出的
    /// method/URI 改写回请求头,再把 McpCtx 挂到 `protocol_state` 供后续代理切面读取。
    fn apply_forward_rewrite(
        session: &mut Session,
        ctx: &mut GatewayCtx,
        state: galax_mcp::McpCtx,
    ) -> Result<bool> {
        if let Some(m) = &state.rewritten_method {
            session.req_header_mut().set_method(m.clone());
        }
        if let Some(u) = &state.rewritten_uri {
            if let Ok(uri) = u.parse::<http::Uri>() {
                session.req_header_mut().set_uri(uri);
            }
        }
        ctx.set_state(state);
        Ok(false)
    }

    /// Forward 前的请求体守卫:请求体超出 pingora 重试缓冲上限时显式拒绝。
    ///
    /// 请求体已在 [`Self::read_jsonrpc`] 中全量读取(JSON-RPC 解析必需),pingora
    /// 转发阶段只能通过 retry buffer 把已读 body 重新注入请求体管道
    /// (`request_body_filter`),该缓冲上限为 pingora-core 的 `BODY_BUF_LIMIT`
    /// (64KB)。超出后缓冲截断,改写请求体永远无法送达上游——上游收到
    /// `Content-Length: N` 却 0 字节 body,必现 504 挂起。此处显式拒绝,
    /// 让客户端立刻得到明确错误,而不是等上游读超时。
    ///
    /// `sse_channel` 非 None(SSE POST)时,错误经会话通道推送 + HTTP 202,
    /// 与 SSE 传输下所有 Forward 错误(上游失败等,见 respond_proxy_error 的
    /// SSE 分支)同语义——直接回 413 会让规范 SSE 客户端把工具结果当传输
    /// 错误丢失。
    async fn forward_with_body_guard(
        session: &mut Session,
        ctx: &mut GatewayCtx,
        state: galax_mcp::McpCtx,
        sse_channel: Option<(&SessionRegistry, &str)>,
    ) -> Result<bool> {
        if !session.retry_buffer_truncated() {
            return Self::apply_forward_rewrite(session, ctx, state);
        }
        let err_resp = galax_mcp::JsonRpcError::new(
            state.request_id.clone(),
            galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
            "请求体超过 64KB 转发缓冲上限,tools/call 转发暂不支持(控制面方法不受影响)",
        );
        match sse_channel {
            Some((registry, sid)) => {
                // 通知(请求缺席 id)超限无法转发:按 JSON-RPC 规范不得回任何
                // 响应,静默 202,不推送错误事件(推送会让客户端当协议错误)。
                if !state.is_notification && !registry.push_message(sid, &err_resp) {
                    // 慢读客户端背压导致响应被丢弃:客户端将永久等不到结果,
                    // 必须累计指标供告警(与 respond_sse 同口径)。
                    crate::metrics::MCP_SSE_DROPPED.inc();
                }
                respond_mcp_short_circuit(session, ctx, 202, "", None).await
            }
            None => {
                let body = serde_json::to_string(&err_resp).unwrap_or_default();
                respond_mcp_short_circuit(session, ctx, 413, &body, None).await
            }
        }
    }

    /// 统一返回 MCP 请求体超限的 413 JSON-RPC 响应并短路。
    async fn reject_payload_too_large(session: &mut Session, ctx: &mut GatewayCtx) -> Result<()> {
        let err_resp = galax_mcp::JsonRpcError::new(
            None,
            galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
            "MCP 请求体超过 10MB 大小上限,触发防 DoS 熔断",
        );
        let body = serde_json::to_string(&err_resp).unwrap_or_default();
        // 负载过大是 413 Payload Too Large 而非 400:HTTP 语义与 MCP 客户端识别都更准确。
        respond_mcp_short_circuit(session, ctx, 413, &body, None).await?;
        Ok(())
    }

    /// 读取并解析 JSON-RPC 请求体 (带 10MB 请求尺寸防护上限与 Batch 显式拒绝)
    async fn read_jsonrpc(
        session: &mut Session,
        ctx: &mut GatewayCtx,
        service_name: Option<String>,
        session_id: Option<String>,
    ) -> Result<Option<(galax_mcp::JsonRpcRequest, galax_mcp::McpCtx)>> {
        let max_body_size: usize = 10 * 1024 * 1024; // 10MB 请求体防 DoS 熔断 (§3.12)

        // 前置检查 Content-Length：已知超限时直接 413 拒绝，无需开启 retry_buffering 或读取流
        if let Some(content_len) = session
            .req_header()
            .headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<usize>().ok())
            && content_len > max_body_size
        {
            Self::reject_payload_too_large(session, ctx).await?;
            return Ok(None);
        }

        // 必须在读取前开启 retry buffer:JSON-RPC 解析需要在 request_filter 阶段
        // 全量读取请求体,而 pingora 转发阶段的 request_body_filter(改写体注入点)
        // 只能拿到 retry buffer 捕获的 body。不开则 Forward 路径上游收到
        // Content-Length: N 却 0 字节请求体,必现 504(见 forward_with_body_guard)。
        session.enable_retry_buffering();
        let mut raw_body = Vec::new();

        while let Some(chunk) = session.read_request_body().await? {
            // 先检查后扩展（饱和加法防溢出），避免单个超大 chunk 先落内存再拒绝
            if raw_body.len().saturating_add(chunk.len()) > max_body_size {
                drop(raw_body);
                Self::reject_payload_too_large(session, ctx).await?;
                return Ok(None);
            }
            raw_body.extend_from_slice(&chunk);
        }

        if raw_body.is_empty() {
            let err_resp = galax_mcp::JsonRpcError::new(
                None,
                galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
                "MCP 请求体不能为空",
            );
            let body = serde_json::to_string(&err_resp).unwrap_or_default();
            respond_mcp_short_circuit(session, ctx, 400, &body, None).await?;
            return Ok(None);
        }

        // §3.15 JSON-RPC Batch 显式拒绝
        let trimmed = raw_body.iter().find(|&&b| !b.is_ascii_whitespace());
        if trimmed == Some(&b'[') {
            let err_resp = galax_mcp::JsonRpcError::new(
                None,
                galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
                "暂不支持批量 JSON-RPC 请求",
            );
            let body = serde_json::to_string(&err_resp).unwrap_or_default();
            respond_mcp_short_circuit(session, ctx, 400, &body, None).await?;
            return Ok(None);
        }

        let request: galax_mcp::JsonRpcRequest = match serde_json::from_slice(&raw_body) {
            Ok(req) => req,
            Err(e) => {
                // JSON-RPC 2.0 错误码语义:-32700 PARSE_ERROR 仅用于「JSON 本身
                // 无法解析」;能解析成 JSON 但不是合法请求对象(缺 method/jsonrpc、
                // 类型错误)属 -32600 INVALID_REQUEST。误标 -32700 会让按错误码
                // 区分重试语义的客户端对格式错误无谓重试。
                let (code, desc) = match e.classify() {
                    serde_json::error::Category::Syntax => (
                        galax_mcp::jsonrpc::error_code::PARSE_ERROR,
                        "JSON-RPC 解析失败",
                    ),
                    _ => (
                        galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
                        "JSON-RPC 请求格式不合法",
                    ),
                };
                let err_resp = galax_mcp::JsonRpcError::new(None, code, format!("{desc}: {e}"));
                let body = serde_json::to_string(&err_resp).unwrap_or_default();
                respond_mcp_short_circuit(session, ctx, 400, &body, None).await?;
                return Ok(None);
            }
        };

        let state = galax_mcp::McpCtx {
            service_name,
            session_id,
            request_id: request.id.clone(),
            ..Default::default()
        };

        Ok(Some((request, state)))
    }
}
