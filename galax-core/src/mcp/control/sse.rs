use super::{
    McpControlPlane, metric_method_label, metric_service_label, respond_mcp_short_circuit,
    respond_session_limit, session_id_from_query,
};
use crate::ProxyCtx;
use crate::mcp::SseSessionGuard;
use crate::proxy::metrics_labels::record_request;
use bytes::Bytes;
use galax_mcp::{DispatchOutcome, McpRegistry, MethodDispatcher, SessionRegistry, SseEvent};
use pingora::Result;
use pingora::proxy::Session;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

impl McpControlPlane {
    /// SSE GET 处理
    pub(super) async fn handle_sse_get(
        session: &mut Session,
        ctx: &mut ProxyCtx,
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
        let _guard = SseSessionGuard::new(
            session_registry.clone(),
            session_id.clone(),
            generation,
            reused,
            ctx.metrics.clone(),
        );

        // 长连接标记:SSE GET 生命周期最长 30 分钟,logging 阶段据此跳过
        // REQUEST_DURATION 直方图(连接时长会全部落进 +Inf 桶,扭曲统计)。
        ctx.plugin.is_long_connection = true;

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

        ctx.plugin.mark_short_circuit(200, Some("MCP"), None);

        // SSE 长连接建立成功,手动计入请求指标(short_circuited 使 logging 跳过
        // REQUESTS 计数,不补记则连接建立完全不可见——监控双重盲区)。
        // 重连复用不重复计数:同一会话断线重连不应被计为两笔新连接。
        if !reused {
            record_request(&ctx.metrics, ctx.route_id(), "GET", 200);
        }

        let ping_interval = Duration::from_secs(15);
        let idle_timeout = Duration::from_secs(1800);
        let mut last_active = Instant::now();
        let mut ping_ticker =
            tokio::time::interval_at(tokio::time::Instant::now() + ping_interval, ping_interval);
        ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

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
                _ = ping_ticker.tick() => {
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
    pub(super) async fn handle_sse_post(
        gateway: &crate::ProxyEngine,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        mcp_registry: &McpRegistry,
        session_registry: &Arc<SessionRegistry>,
        service_name: Option<String>,
        mcp_snapshot: std::sync::Arc<galax_mcp::McpGatewaySnapshot>,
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

        if !session_registry.contains(&sid) {
            let err = crate::GatewayErrorResponse::new_json(
                None,
                "NotFound",
                &format!("SSE 会话不存在或已断开: {sid}"),
            );
            return respond_mcp_short_circuit(session, ctx, 404, &err, None).await;
        }

        let (request, mut state) =
            match Self::read_jsonrpc(gateway, session, ctx, service_name, Some(sid.clone())).await?
            {
                Some(v) => v,
                None => return Ok(true),
            };
        state.response_buffer_limit = mcp_snapshot.response_buffer_limit();
        state.mcp_snapshot = Some(mcp_snapshot);
        state.transport_mode = galax_mcp::TransportMode::Sse;

        let outcome = MethodDispatcher::dispatch(mcp_registry, &mut state, &request);
        // service/method 标签经白名单降基数,详见 metric_service_label/metric_method_label
        let svc_label = metric_service_label(
            mcp_registry,
            state.service_name.as_deref().unwrap_or("aggregate"),
        );
        let method_label = metric_method_label(&request.method);
        gateway
            .resources
            .metrics
            .mcp_requests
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
}
