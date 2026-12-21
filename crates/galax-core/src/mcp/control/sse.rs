use super::{
    McpControlPlane, McpDispatchContext, respond_mcp_short_circuit, respond_session_limit,
    session_id_from_query,
};
use crate::ProxyCtx;
use crate::mcp::SseSessionGuard;
use crate::proxy::metrics_labels::record_request_for_ctx;
use crate::proxy::plugin_runner::run_local_response_filters;
use bytes::Bytes;
use galax_mcp::{SseEndpointMode, SseEvent};
use pingora::Result;
use pingora::proxy::Session;
use std::time::{Duration, Instant};

/// 发送 SSE 长连接响应头并在首次建连时下发 `endpoint` 控制事件。
async fn write_sse_stream_handshake(
    session: &mut Session,
    ctx: &mut ProxyCtx,
    prefix: &str,
    mode: SseEndpointMode,
    service_name: Option<&str>,
    session_id: &str,
    reused: bool,
) -> Result<()> {
    let mut header = pingora::http::ResponseHeader::build(200, Some(16))
        .map_err(|_| pingora::Error::new_str("HeaderBuildError"))?;
    header.insert_header("Content-Type", "text/event-stream")?;
    header.insert_header("Cache-Control", "no-cache")?;
    header.insert_header("Connection", "keep-alive")?;
    header.insert_header("X-Accel-Buffering", "no")?;
    // 跨域头完全由路由挂载的 Cors 等本地响应插件决定，不再硬编码通配符 `*`
    if let Some(res) = ctx.with_plugin_ctx(|plugins, plugin_ctx| {
        run_local_response_filters(session, &mut header, plugins, plugin_ctx)
    }) {
        res?;
    }
    session
        .write_response_header(Box::new(header), false)
        .await?;

    // 仅首次建连下发 endpoint 事件：重连复用会话时客户端已持有该会话的
    // endpoint（含 session_id），重复下发会使客户端误以为会话被重置。
    if !reused {
        let message_endpoint = galax_mcp::transport::sse::build_message_endpoint(
            prefix,
            service_name,
            session_id,
            mode,
        );
        let endpoint_event = SseEvent::new_event(session_id, "endpoint", &message_endpoint);
        session
            .write_response_body(Some(Bytes::from(endpoint_event.to_bytes())), false)
            .await?;
    }
    Ok(())
}

impl McpControlPlane {
    /// SSE GET 处理
    pub(super) async fn handle_sse_get(
        session: &mut Session,
        ctx: &mut ProxyCtx,
        dispatch: McpDispatchContext<'_>,
    ) -> Result<bool> {
        let McpDispatchContext {
            gateway,
            mcp,
            session_registry,
            service_name,
        } = dispatch;
        let shutdown = gateway.shutdown_token();
        // 2024-11-05 SSE 规范:客户端断线重连时携带 ?session_id= 复用既有会话,
        // 服务端应复用其事件通道而非重新分配(否则重连后已推送事件与后续
        // POST 的会话关联全部断裂)。解析与 handle_sse_post 共用同一 helper。
        let reconnect_sid = session_id_from_query(session);

        // 复用成功:会话仍存在,接管其出站通道(不 create、不重复计数、
        // 不再下发 endpoint 事件);复用失败(会话不存在/已断开清理)按原逻辑新建。
        let (session_id, mut rx, generation, reused) = match reconnect_sid {
            Some(sid) => match session_registry.take_out_rx(&sid, service_name.as_deref()) {
                Some((rx, generation)) => (sid, rx, generation, true),
                None => match session_registry.create(service_name.clone()) {
                    Some((sid, rx)) => (sid, rx, 0, false),
                    None => {
                        return respond_session_limit(&gateway.resources.metrics, session, ctx)
                            .await;
                    }
                },
            },
            None => match session_registry.create(service_name.clone()) {
                Some((sid, rx)) => (sid, rx, 0, false),
                None => {
                    return respond_session_limit(&gateway.resources.metrics, session, ctx).await;
                }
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
            gateway.resources.metrics.clone(),
        );

        // 在写响应头前即进入 MCP 控制面长连接状态：SSE GET 生命周期最长 30 分钟，
        // logging 阶段据此跳过 REQUEST_DURATION 直方图；同时若握手写回失败，
        // 异常路径也能从状态机识别已接管响应，避免二次错误响应覆盖半截流。
        ctx.mark_local_responded("MCP", 200, true);

        write_sse_stream_handshake(
            session,
            ctx,
            mcp.path_prefix(),
            mcp.sse_endpoint_mode(),
            service_name.as_deref(),
            &session_id,
            reused,
        )
        .await?;

        // SSE 长连接建立成功,手动计入请求指标(网关自管本地响应使 logging 跳过
        // REQUESTS 计数,不补记则连接建立完全不可见——监控双重盲区)。
        // 重连复用不重复计数:同一会话断线重连不应被计为两笔新连接。
        if !reused {
            record_request_for_ctx(&gateway.resources.metrics, ctx, "GET", 200);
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
                        // 保活使用静态零分配 SSE 注释帧 (: ping\r\n\r\n)
                        if session
                            .write_response_body(Some(Bytes::from_static(b": ping\r\n\r\n")), false)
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
        session: &mut Session,
        ctx: &mut ProxyCtx,
        dispatch: McpDispatchContext<'_>,
    ) -> Result<bool> {
        let McpDispatchContext {
            gateway,
            mcp: mcp_snapshot,
            session_registry,
            service_name,
        } = dispatch;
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
                return respond_mcp_short_circuit(
                    &gateway.resources.metrics,
                    session,
                    ctx,
                    400,
                    err,
                    None,
                )
                .await;
            }
        };

        if !session_registry.contains_for_service(&sid, service_name.as_deref()) {
            let err = crate::GatewayErrorResponse::new_json(
                None,
                "NotFound",
                &format!("SSE 会话不存在、已断开或不属于当前 MCP 服务: {sid}"),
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

        Self::dispatch_and_respond_post(super::jsonrpc::McpPostDispatch {
            gateway,
            session,
            ctx,
            service_name,
            session_id: Some(sid.clone()),
            mcp_snapshot,
            sse_target: Some((session_registry.as_ref(), sid.as_str())),
        })
        .await
    }
}
