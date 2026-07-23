//! MCP 控制面处理模块:控制面短路响应、Accept/Batch/405/尺寸校验与 SSE GET 握手。

use crate::GatewayCtx;
use galax_mcp::{DispatchOutcome, MethodDispatcher};
use pingora::Result;
use pingora::proxy::Session;
use std::collections::HashMap;
use std::sync::Arc;

pub struct McpControlPlane;

impl McpControlPlane {
    /// 统一处理 MCP 请求的分流、校验与控制面短路。
    pub async fn handle_mcp_request(
        gateway: &crate::Gateway,
        session: &mut Session,
        ctx: &mut GatewayCtx,
    ) -> Result<bool> {
        let mcp_registry = gateway.state.load().mcp_registry.clone();
        let session_registry = gateway.session_registry.clone();
        let base = gateway.base_config.load();
        let prefix = base.mcp.path_prefix.clone();
        let mode = base.mcp.sse_endpoint_mode;

        let path = session.req_header().uri.path().to_string();
        let method = session.req_header().method.clone();

        let custom_paths: Vec<(String, Option<String>)> = base
            .mcp_services
            .iter()
            .map(|s| (s.id.clone(), s.base_path.clone()))
            .collect();
        drop(base);

        let endpoint = galax_mcp::match_endpoint_custom(&path, &prefix, &custom_paths);

        let service_name = match &endpoint {
            galax_mcp::EndpointMatch::StreamableHttp { service_name }
            | galax_mcp::EndpointMatch::Sse { service_name }
            | galax_mcp::EndpointMatch::Messages { service_name } => service_name.clone(),
            galax_mcp::EndpointMatch::NoMatch => {
                let err =
                    crate::GatewayErrorResponse::new_json(None, "Not Found", "MCP 端点不匹配");
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 404, &err, None).await;
                return Ok(true);
            }
        };

        match (method, &endpoint) {
            (http::Method::POST, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                Self::handle_streamable_post(gateway, session, ctx, &mcp_registry, service_name)
                    .await
            }
            (http::Method::GET, galax_mcp::EndpointMatch::Sse { .. }) => {
                Self::handle_sse_get(session, ctx, &session_registry, &prefix, mode, service_name)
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
            (http::Method::GET, galax_mcp::EndpointMatch::StreamableHttp { .. }) => {
                // 按设计文档 §3.13: Streamable HTTP GET 端点返回 405 Method Not Allowed
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Method Not Allowed",
                    "Streamable HTTP 主端点仅支持 POST。建立 SSE 长连接请访问 /mcp-servers/{service}/sse",
                );
                let mut headers = HashMap::new();
                headers.insert("Allow".to_string(), "POST, OPTIONS".to_string());
                let _ = crate::respond_short_circuit(session, 405, &err, Some(headers)).await;
                Ok(true)
            }
            _ => {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Method Not Allowed",
                    "该 MCP 端点不支持此 HTTP 方法",
                );
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 405, &err, None).await;
                Ok(true)
            }
        }
    }

    /// Streamable HTTP POST 处理
    async fn handle_streamable_post(
        _gateway: &crate::Gateway,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        mcp_registry: &galax_mcp::McpRegistry,
        service_name: Option<String>,
    ) -> Result<bool> {
        // §3.14 Accept 校验
        if let Some(accept) = session
            .req_header()
            .headers
            .get("accept")
            .and_then(|v| v.to_str().ok())
        {
            if !accept.contains("application/json")
                && !accept.contains("text/event-stream")
                && accept != "*/*"
            {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Not Acceptable",
                    "Accept 头必须包含 application/json 或 text/event-stream",
                );
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 406, &err, None).await;
                return Ok(true);
            }
        }

        // 解析 Session-Id Header / Query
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
        crate::metrics::MCP_REQUESTS
            .with_label_values(&[
                state.service_name.as_deref().unwrap_or("aggregate"),
                &request.method,
                "streamable",
            ])
            .inc();

        match outcome {
            DispatchOutcome::Response(resp) => {
                let body = serde_json::to_string(&resp).unwrap_or_default();
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 200, &body, None).await;
                Ok(true)
            }
            DispatchOutcome::Error(err) => {
                let body = serde_json::to_string(&err).unwrap_or_default();
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 200, &body, None).await;
                Ok(true)
            }
            DispatchOutcome::Accepted => {
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 202, "", None).await;
                Ok(true)
            }
            DispatchOutcome::Forward => {
                if let Some(m) = &state.rewritten_method {
                    session.req_header_mut().set_method(m.clone());
                }
                if let Some(u) = &state.rewritten_uri {
                    if let Ok(uri) = u.parse::<http::Uri>() {
                        session.req_header_mut().set_uri(uri);
                    }
                }
                ctx.protocol_state = Some(Box::new(state));
                Ok(false)
            }
        }
    }

    /// SSE GET 处理
    async fn handle_sse_get(
        session: &mut Session,
        ctx: &mut GatewayCtx,
        session_registry: &Arc<galax_mcp::SessionRegistry>,
        prefix: &str,
        mode: galax_mcp::SseEndpointMode,
        service_name: Option<String>,
    ) -> Result<bool> {
        let (session_id, mut rx) = match session_registry.create() {
            Some(v) => v,
            None => {
                log::warn!("SSE 会话数已达上限 10000，拒绝新建连接并返回 503");
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Service Unavailable",
                    "SSE 会话数达到上限 (10000),请稍后重试",
                );
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 503, &err, None).await;
                return Ok(true);
            }
        };
        // 关键修复:create 成功后立即创建 RAII Guard,若后续 write 失败 ? 退出也能自动清理 DashMap 与 forwarder
        let _guard =
            super::session::SseSessionGuard::new(session_registry.clone(), session_id.clone());

        let message_endpoint = galax_mcp::transport::sse::build_message_endpoint(
            prefix,
            service_name.as_deref(),
            &session_id,
            mode,
        );
        let endpoint_event =
            galax_mcp::SseEvent::new_event(&session_id, "endpoint", &message_endpoint);

        let mut header = pingora::http::ResponseHeader::build(200, Some(16))
            .map_err(|_| pingora::Error::new_str("HeaderBuildError"))?;
        header.insert_header("Content-Type", "text/event-stream")?;
        header.insert_header("Cache-Control", "no-cache")?;
        header.insert_header("Connection", "keep-alive")?;
        header.insert_header("X-Accel-Buffering", "no")?;
        session
            .write_response_header(Box::new(header), false)
            .await?;

        session
            .write_response_body(Some(bytes::Bytes::from(endpoint_event.to_bytes())), false)
            .await?;

        ctx.short_circuited = true;

        let ping_interval = std::time::Duration::from_secs(15);
        let idle_timeout = std::time::Duration::from_secs(1800);
        let mut last_active = std::time::Instant::now();

        loop {
            tokio::select! {
                ev = rx.recv() => {
                    match ev {
                        Some(ev) => {
                            last_active = std::time::Instant::now();
                            if session.write_response_body(Some(bytes::Bytes::from(ev.to_bytes())), false).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = tokio::time::sleep(ping_interval) => {
                    if last_active.elapsed() >= idle_timeout {
                        log::info!("SSE 会话 [id={}] 超过 30 分钟无业务数据交互，已自动关闭连接并清理资源", session_id);
                        break;
                    }
                    // 关键修复:保活使用 SSE 标准注释帧 (: ping\r\n\r\n),避免触发客户端 onmessage 造成 JSON 解析报错
                    let ping = galax_mcp::SseEvent::new_comment(&session_id, "ping");
                    if session.write_response_body(Some(bytes::Bytes::from(ping.to_bytes())), false).await.is_err() {
                        break;
                    }
                }
            }
        }

        let _ = session.write_response_body(None, true).await;
        Ok(true)
    }

    /// SSE POST 处理
    async fn handle_sse_post(
        _gateway: &crate::Gateway,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        mcp_registry: &galax_mcp::McpRegistry,
        session_registry: &Arc<galax_mcp::SessionRegistry>,
        service_name: Option<String>,
    ) -> Result<bool> {
        let session_id = session
            .req_header()
            .headers
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(String::from)
            .or_else(|| {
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
            });

        let sid = match session_id {
            Some(id) => id,
            None => {
                let err = crate::GatewayErrorResponse::new_json(
                    None,
                    "Bad Request",
                    "SSE POST 请求缺少 ?session_id= 参数",
                );
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 400, &err, None).await;
                return Ok(true);
            }
        };

        if session_registry.get(&sid).is_none() {
            let err = crate::GatewayErrorResponse::new_json(
                None,
                "NotFound",
                &format!("SSE 会话不存在或已断开: {sid}"),
            );
            ctx.short_circuited = true;
            let _ = crate::respond_short_circuit(session, 404, &err, None).await;
            return Ok(true);
        }

        let (request, mut state) =
            match Self::read_jsonrpc(session, ctx, service_name, Some(sid.clone())).await? {
                Some(v) => v,
                None => return Ok(true),
            };
        state.transport_mode = galax_mcp::TransportMode::Sse;

        let outcome = MethodDispatcher::dispatch(mcp_registry, &mut state, &request);
        crate::metrics::MCP_REQUESTS
            .with_label_values(&[
                state.service_name.as_deref().unwrap_or("aggregate"),
                &request.method,
                "sse",
            ])
            .inc();

        match outcome {
            DispatchOutcome::Response(resp) => {
                Self::sse_push(session_registry, &sid, &resp);
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 202, "", None).await;
                Ok(true)
            }
            DispatchOutcome::Error(err) => {
                Self::sse_push(session_registry, &sid, &err);
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 202, "", None).await;
                Ok(true)
            }
            DispatchOutcome::Accepted => {
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 202, "", None).await;
                Ok(true)
            }
            DispatchOutcome::Forward => {
                if let Some(m) = &state.rewritten_method {
                    session.req_header_mut().set_method(m.clone());
                }
                if let Some(u) = &state.rewritten_uri {
                    if let Ok(uri) = u.parse::<http::Uri>() {
                        session.req_header_mut().set_uri(uri);
                    }
                }
                ctx.protocol_state = Some(Box::new(state));
                Ok(false)
            }
        }
    }

    /// 读取并解析 JSON-RPC 请求体 (带 10MB 请求尺寸防护上限与 Batch 显式拒绝)
    async fn read_jsonrpc(
        session: &mut Session,
        ctx: &mut GatewayCtx,
        service_name: Option<String>,
        session_id: Option<String>,
    ) -> Result<Option<(galax_mcp::JsonRpcRequest, galax_mcp::McpCtx)>> {
        let mut raw_body = Vec::new();
        let max_body_size = 10 * 1024 * 1024; // 10MB 请求体防 DoS 熔断 (§3.12)

        while let Some(chunk) = session.read_request_body().await? {
            raw_body.extend_from_slice(&chunk);
            if raw_body.len() > max_body_size {
                let err_resp = galax_mcp::JsonRpcError::new(
                    None,
                    galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
                    "MCP 请求体超过 10MB 大小上限,触发防 DoS 熔断",
                );
                let body = serde_json::to_string(&err_resp).unwrap_or_default();
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 400, &body, None).await;
                return Ok(None);
            }
        }

        if raw_body.is_empty() {
            let err_resp = galax_mcp::JsonRpcError::new(
                None,
                galax_mcp::jsonrpc::error_code::INVALID_REQUEST,
                "MCP 请求体不能为空",
            );
            let body = serde_json::to_string(&err_resp).unwrap_or_default();
            ctx.short_circuited = true;
            let _ = crate::respond_short_circuit(session, 400, &body, None).await;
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
            ctx.short_circuited = true;
            let _ = crate::respond_short_circuit(session, 400, &body, None).await;
            return Ok(None);
        }

        let request: galax_mcp::JsonRpcRequest = match serde_json::from_slice(&raw_body) {
            Ok(req) => req,
            Err(e) => {
                let err_resp = galax_mcp::JsonRpcError::new(
                    None,
                    galax_mcp::jsonrpc::error_code::PARSE_ERROR,
                    format!("JSON-RPC 解析失败: {e}"),
                );
                let body = serde_json::to_string(&err_resp).unwrap_or_default();
                ctx.short_circuited = true;
                let _ = crate::respond_short_circuit(session, 400, &body, None).await;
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

    fn sse_push<T: serde::Serialize>(
        session_registry: &galax_mcp::SessionRegistry,
        session_id: &str,
        payload: &T,
    ) {
        let data = serde_json::to_string(payload).unwrap_or_default();
        let event = galax_mcp::SseEvent::new_event(session_id, "message", &data);
        if let Some(tx) = session_registry.get(session_id) {
            if let Err(e) = tx.try_send(event) {
                match e {
                    tokio::sync::mpsc::error::TrySendError::Full(_) => {
                        log::warn!("SSE 会话 [id={session_id}] 通道积压已满，响应已丢弃");
                    }
                    tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                        log::warn!("SSE 会话 [id={session_id}] 通道已关闭，推送取消");
                    }
                }
            }
        }
    }
}
