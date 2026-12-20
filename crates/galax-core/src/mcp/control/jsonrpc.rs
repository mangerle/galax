use super::{
    McpControlPlane, McpDispatchContext, metric_method_label, metric_service_label,
    respond_mcp_short_circuit,
};
use crate::ProxyCtx;
use galax_mcp::{
    DispatchOutcome, McpCallerContext, McpRegistry, MethodDispatcher, SessionRegistry,
    parse_comma_roles,
};
use pingora::Result;
use pingora::proxy::Session;

/// Streamable POST 与 SSE POST 公共分发上下文参数对象。
pub(super) struct McpPostDispatch<'a> {
    pub(super) gateway: &'a crate::ProxyEngine,
    pub(super) session: &'a mut Session,
    pub(super) ctx: &'a mut ProxyCtx,
    pub(super) service_name: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) mcp_snapshot: std::sync::Arc<galax_mcp::McpGatewaySnapshot>,
    pub(super) sse_target: Option<(&'a SessionRegistry, &'a str)>,
}

impl McpControlPlane {
    /// Streamable HTTP POST 处理
    pub(super) async fn handle_streamable_post(
        session: &mut Session,
        ctx: &mut ProxyCtx,
        dispatch: McpDispatchContext<'_>,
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
                return respond_mcp_short_circuit(session, ctx, 406, err, None).await;
            }
        }

        // Streamable 路径是无状态实现：会话注册表仅服务 SSE GET/POST，直接忽略
        // 客户端可能携带的 Mcp-Session-Id 请求头，避免每请求无意义读取与字符串分配。
        let McpDispatchContext {
            gateway,
            mcp: mcp_snapshot,
            service_name,
            ..
        } = dispatch;

        Self::dispatch_and_respond_post(McpPostDispatch {
            gateway,
            session,
            ctx,
            service_name,
            session_id: None,
            mcp_snapshot,
            sse_target: None,
        })
        .await
    }

    /// 合并 Streamable POST 与 SSE POST 的公共 JSON-RPC 读取、方法分发、指标计数与响应写回骨架。
    pub(super) async fn dispatch_and_respond_post(params: McpPostDispatch<'_>) -> Result<bool> {
        let McpPostDispatch {
            gateway,
            session,
            ctx,
            service_name,
            session_id,
            mcp_snapshot,
            sse_target,
        } = params;

        let (request, mut state) =
            match Self::read_jsonrpc(gateway, session, ctx, service_name, session_id).await? {
                Some(v) => v,
                None => return Ok(true),
            };
        let mcp_registry = mcp_snapshot.registry();
        state.response_buffer_limit = mcp_snapshot.response_buffer_limit();
        state.mcp_snapshot = Some(mcp_snapshot.clone());
        state.transport_mode = if sse_target.is_some() {
            galax_mcp::TransportMode::Sse
        } else {
            galax_mcp::TransportMode::Streamable
        };
        state.caller = Self::extract_mcp_caller_context(
            session,
            ctx,
            mcp_registry,
            state.service_name.as_deref(),
        );

        let outcome = MethodDispatcher::dispatch(mcp_registry, &mut state, &request);
        // service/method 标签经白名单降基数,详见 metric_service_label/metric_method_label
        let svc_label = metric_service_label(
            mcp_registry,
            state.service_name.as_deref().unwrap_or("aggregate"),
        );
        let method_label = metric_method_label(&request.method);
        let transport_label = if sse_target.is_some() {
            "sse"
        } else {
            "streamable"
        };
        gateway
            .resources
            .metrics
            .mcp_requests
            .with_label_values(&[svc_label, method_label, transport_label])
            .inc();

        match outcome {
            DispatchOutcome::Response(resp) => match sse_target {
                Some((reg, sid)) => Self::respond_sse(session, ctx, reg, sid, &resp).await,
                None => Self::respond_jsonrpc(session, ctx, &resp, 200).await,
            },
            DispatchOutcome::ToolsList(page) => match sse_target {
                Some((reg, sid)) => Self::respond_sse(session, ctx, reg, sid, &page).await,
                None => Self::respond_jsonrpc(session, ctx, &page, 200).await,
            },
            DispatchOutcome::Error(err) => match sse_target {
                Some((reg, sid)) => Self::respond_sse(session, ctx, reg, sid, &err).await,
                None => Self::respond_jsonrpc(session, ctx, &err, 200).await,
            },
            DispatchOutcome::Accepted => Self::respond_accepted(session, ctx).await,
            DispatchOutcome::Forward => {
                Self::forward_with_body_guard(session, ctx, state, sse_target).await
            }
        }
    }

    /// 从 HTTP 请求头与 W3C Trace 上下文提取 MCP 调用方治理信息。
    fn extract_mcp_caller_context(
        session: &Session,
        ctx: &ProxyCtx,
        registry: &McpRegistry,
        service_name: Option<&str>,
    ) -> McpCallerContext {
        let headers = &session.req_header().headers;
        let role_header = service_name
            .and_then(|name| registry.get(name))
            .map(|svc| svc.governor().role_header())
            .unwrap_or("X-Mcp-Role");
        let caller_header = service_name
            .and_then(|name| registry.get(name))
            .map(|svc| svc.governor().caller_header())
            .unwrap_or("X-Mcp-Caller");

        let roles = headers
            .get(role_header)
            .and_then(|v| v.to_str().ok())
            .map(parse_comma_roles)
            .unwrap_or_default();
        let caller_id = headers
            .get(caller_header)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let trace_id = ctx.trace_ctx().map(|t| t.trace_id_hex());

        // 聚合入口下不同服务可能配置不同的自定义头，按需收集非默认头值
        let mut custom_headers = Vec::new();
        if service_name.is_none() {
            for svc in registry.services_map().values() {
                for custom_name in [svc.governor().role_header(), svc.governor().caller_header()] {
                    if !custom_name.eq_ignore_ascii_case("X-Mcp-Role")
                        && !custom_name.eq_ignore_ascii_case("X-Mcp-Caller")
                        && !custom_headers
                            .iter()
                            .any(|(k, _): &(String, String)| k.eq_ignore_ascii_case(custom_name))
                        && let Some(val) = headers.get(custom_name).and_then(|v| v.to_str().ok())
                    {
                        custom_headers.push((custom_name.to_ascii_lowercase(), val.to_string()));
                    }
                }
            }
        }

        McpCallerContext {
            roles,
            caller_id,
            trace_id,
            custom_headers,
        }
    }

    /// 序列化 JSON-RPC payload 为 body 并短路(Streamable 用)。
    pub(super) async fn respond_jsonrpc<T: serde::Serialize>(
        session: &mut Session,
        ctx: &mut ProxyCtx,
        payload: &T,
        status: u16,
    ) -> Result<bool> {
        let body = serde_json::to_vec(payload).unwrap_or_default();
        respond_mcp_short_circuit(session, ctx, status, body, None).await
    }

    /// 经 SSE 通道推送 payload 并短路 202(SSE 用)。
    pub(super) async fn respond_sse<T: serde::Serialize>(
        session: &mut Session,
        ctx: &mut ProxyCtx,
        session_registry: &SessionRegistry,
        sid: &str,
        payload: &T,
    ) -> Result<bool> {
        if !session_registry.push_message(sid, payload) {
            // 慢读客户端背压导致 tools/call 响应被丢弃:客户端将永久等不到结果,
            // 必须累计指标供告警,不能只靠日志。
            ctx.metrics.mcp_sse_dropped.inc();
        }
        respond_mcp_short_circuit(session, ctx, 202, bytes::Bytes::new(), None).await
    }

    /// 通知类请求短路 202(两种传输共用)。
    pub(super) async fn respond_accepted(
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> Result<bool> {
        respond_mcp_short_circuit(session, ctx, 202, bytes::Bytes::new(), None).await
    }

    /// 将 tools/call 分发产出的改写结果写回请求行并挂载协议状态,返回 Forward(不短路)。
    ///
    /// Streamable POST 与 SSE POST 的 Forward 分支共用:把 dispatcher 产出的
    /// method/URI 改写回请求头,再把 McpCtx 挂到 `protocol_state` 供后续代理切面读取。
    pub(super) fn apply_forward_rewrite(
        session: &mut Session,
        ctx: &mut ProxyCtx,
        state: galax_mcp::McpCtx,
    ) -> Result<bool> {
        if let Some(m) = &state.rewritten_method {
            session.req_header_mut().set_method(m.clone());
        }
        if let Some(u) = &state.rewritten_uri {
            let uri: http::Uri = u.parse().map_err(|error| {
                log::error!("MCP 改写目标 URI [{}] 解析失败: {:?}", u, error);
                pingora::Error::new_str("InvalidRewrittenUri")
            })?;
            session.req_header_mut().set_uri(uri);
        }
        ctx.set_mcp_ctx(state);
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
    pub(super) async fn forward_with_body_guard(
        session: &mut Session,
        ctx: &mut ProxyCtx,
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
                    ctx.metrics.mcp_sse_dropped.inc();
                }
                respond_mcp_short_circuit(session, ctx, 202, bytes::Bytes::new(), None).await
            }
            None => {
                let body = serde_json::to_vec(&err_resp).unwrap_or_default();
                respond_mcp_short_circuit(session, ctx, 413, body, None).await
            }
        }
    }

    /// 统一返回 MCP 请求体超限的 413 JSON-RPC 响应并短路。
    pub(super) async fn reject_payload_too_large(
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> Result<()> {
        let err_resp = galax_mcp::JsonRpcError::new(
            None,
            galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
            "MCP 请求体超过 10MB 大小上限,触发防 DoS 熔断",
        );
        let body = serde_json::to_vec(&err_resp).unwrap_or_default();
        // 负载过大是 413 Payload Too Large 而非 400:HTTP 语义与 MCP 客户端识别都更准确。
        respond_mcp_short_circuit(session, ctx, 413, body, None).await?;
        Ok(())
    }

    /// 实例级 MCP 请求内存预算耗尽时返回 503，避免并发大请求压垮进程。
    async fn reject_memory_budget(session: &mut Session, ctx: &mut ProxyCtx) -> Result<()> {
        let err_resp = galax_mcp::JsonRpcError::new(
            None,
            galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
            "MCP 请求内存预算已耗尽，请稍后重试",
        );
        let body = serde_json::to_vec(&err_resp).unwrap_or_default();
        respond_mcp_short_circuit(session, ctx, 503, body, None).await?;
        Ok(())
    }

    /// 读取并解析 JSON-RPC 请求体 (带 10MB 请求尺寸防护上限、实例预算与 Batch 显式拒绝)
    pub(super) async fn read_jsonrpc(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        service_name: Option<String>,
        session_id: Option<String>,
    ) -> Result<Option<(galax_mcp::JsonRpcRequest, galax_mcp::McpCtx)>> {
        let max_body_size: usize = 10 * 1024 * 1024; // 10MB 请求体防 DoS 熔断 (§3.12)

        // 前置检查 Content-Length：已知超限时直接 413 拒绝，无需开启 retry_buffering 或读取流
        let content_length_hint = session
            .req_header()
            .headers
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<usize>().ok());
        if let Some(content_len) = content_length_hint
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
        // 按已声明的 Content-Length 预分配但设置上限，避免恶意超大声明触发单请求巨量预分配。
        const INITIAL_BODY_CAPACITY_LIMIT: usize = 64 * 1024;
        let initial_capacity = content_length_hint
            .unwrap_or(0)
            .min(INITIAL_BODY_CAPACITY_LIMIT)
            .min(max_body_size);
        let mut raw_body = Vec::with_capacity(initial_capacity);
        let mut request_reservation =
            galax_mcp::McpMemoryReservation::new(gateway.resources.mcp_request_budget.clone());

        while let Some(chunk) = session.read_request_body().await? {
            // 先检查后扩展（饱和加法防溢出），避免单个超大 chunk 先落内存再拒绝
            if raw_body.len().saturating_add(chunk.len()) > max_body_size {
                drop(raw_body);
                Self::reject_payload_too_large(session, ctx).await?;
                return Ok(None);
            }
            if !request_reservation.try_grow(chunk.len()) {
                drop(raw_body);
                Self::reject_memory_budget(session, ctx).await?;
                return Ok(None);
            }
            raw_body.extend_from_slice(&chunk);
        }

        // 与普通 HTTP 路由共用请求体插件链，对客户端原始 JSON-RPC 负载执行安全校验/改写。
        // 必须在解析前执行，保证 WAF、Schema 校验、请求体摘要验签、大小限制等插件对 MCP
        // 路由同样生效；插件短路或 Fail-Closed 时响应已写出，ReadError 用于终止后续转发。
        let mut filtered_body = Some(bytes::Bytes::from(raw_body));
        crate::proxy::request_body::run_request_body_stage(session, &mut filtered_body, true, ctx)
            .await?;
        // 直接保留 Bytes 所有权，避免再次整段复制；解析阶段仅借用切片。
        let raw_body = filtered_body.unwrap_or_default();
        if raw_body.len() > max_body_size {
            Self::reject_payload_too_large(session, ctx).await?;
            return Ok(None);
        }

        if raw_body.is_empty() {
            let err_resp = galax_mcp::JsonRpcError::new(
                None,
                galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
                "MCP 请求体不能为空",
            );
            let body = serde_json::to_vec(&err_resp).unwrap_or_default();
            respond_mcp_short_circuit(session, ctx, 400, body, None).await?;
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
            let body = serde_json::to_vec(&err_resp).unwrap_or_default();
            respond_mcp_short_circuit(session, ctx, 400, body, None).await?;
            return Ok(None);
        }

        // 小载荷（< 64KB）直接在当前异步任务同步解析，避免跨线程 spawn_blocking 调度开销；
        // 仅大载荷预留解析缓冲后卸载到阻塞线程池。
        const BLOCKING_PARSE_THRESHOLD: usize = 64 * 1024;
        let (request, request_reservation) = if raw_body.len() < BLOCKING_PARSE_THRESHOLD {
            let parsed = serde_json::from_slice::<galax_mcp::JsonRpcRequest>(&raw_body);
            (parsed, request_reservation)
        } else {
            if !request_reservation.try_grow(raw_body.len()) {
                drop(raw_body);
                Self::reject_memory_budget(session, ctx).await?;
                return Ok(None);
            }
            let parsed = tokio::task::spawn_blocking(move || {
                let parsed = serde_json::from_slice::<galax_mcp::JsonRpcRequest>(&raw_body);
                (parsed, request_reservation)
            })
            .await;
            match parsed {
                Ok(value) => value,
                Err(error) => {
                    log::error!("MCP JSON-RPC 阻塞解析任务异常退出: {error}");
                    let err_resp = galax_mcp::JsonRpcError::new(
                        None,
                        galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
                        "MCP 请求解析任务异常退出",
                    );
                    let body = serde_json::to_vec(&err_resp).unwrap_or_default();
                    respond_mcp_short_circuit(session, ctx, 500, body, None).await?;
                    return Ok(None);
                }
            }
        };
        let request: galax_mcp::JsonRpcRequest = match request {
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
                let body = serde_json::to_vec(&err_resp).unwrap_or_default();
                respond_mcp_short_circuit(session, ctx, 400, body, None).await?;
                return Ok(None);
            }
        };

        let mut state = galax_mcp::McpCtx::default();
        state.service_name = service_name;
        state.session_id = session_id;
        state.request_id = request.id.clone();
        state.set_request_reservation(request_reservation);
        state.set_response_budget(gateway.resources.mcp_response_budget.clone());

        Ok(Some((request, state)))
    }
}
