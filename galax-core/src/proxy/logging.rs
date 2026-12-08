use pingora::proxy::Session;

use galax_plugin::GatewayCtx;
use galax_router::UpstreamTarget;

use super::timeout::record_request;
use crate::engine::Gateway;
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::mcp;
use crate::metrics;

impl Gateway {
    pub(crate) async fn handle_logging(
        &self,
        session: &mut Session,
        _e: Option<&pingora::Error>,
        ctx: &mut GatewayCtx,
    ) {
        ctx.release_target_instance();
        if ctx.request_start.is_some() {
            metrics::ACTIVE_REQUESTS.dec();
        }
        if ctx.has_incremented_ws_active {
            metrics::WS_ACTIVE_CONNECTIONS.dec();
        }

        {
            let method = session.req_header().method.as_str();
            let route = ctx.route_id();

            if !ctx.short_circuited {
                // fail_to_proxy 已在 logging 前设置 upstream_status;
                // 但若 fail_to_proxy 自身写响应失败,upstream_status 可能仍为 None。
                // 回退 502 而非 0:status=0 是无意义标签,污染监控面板,
                // 502(Bad Gateway)是「上游无响应」最接近的语义。
                let status = ctx.upstream_status.unwrap_or(502);
                record_request(route, method, status);
            }

            // 长连接(WS/SSE GET)不记 REQUEST_DURATION:连接时长语义不符,
            // 最坏 30 分钟全部落进上限 10s 直方图的 +Inf 桶,扭曲请求耗时统计。
            if !ctx.is_websocket && !ctx.is_long_connection {
                if let Some(start) = ctx.request_start {
                    let elapsed = start.elapsed().as_secs_f64();
                    // method 标签同样降基数:扩展方法归并为 "other"(见 metric_method_label)
                    metrics::REQUEST_DURATION
                        .with_label_values(&[route, super::timeout::metric_method_label(method)])
                        .observe(elapsed);
                }
            }
        }

        let plugins = ctx.plugins.clone();
        if let Some(ref plugins) = plugins {
            for plugin in plugins.iter() {
                if !plugin
                    .phases()
                    .contains(galax_plugin::PluginPhases::LOGGING)
                {
                    continue;
                }
                plugin.logging(session, ctx).await;
            }
        }

        // 统一输出请求访问日志（Access Log）到 log::info!(target: "access", ...)
        // 日志级别未启用时立即短路，避免在热路径上无谓构造 5+ 个中间字符串。
        if !log::log_enabled!(target: "access", log::Level::Info) {
            return;
        }
        let target_service = Self::resolve_target_service(ctx);
        let target_peer = if let Some(ref inst) = ctx.target_instance {
            format!("{}:{}", inst.ip, inst.port)
        } else {
            "-".to_string()
        };
        let upstream_uri = ctx
            .upstream_uri
            .as_deref()
            .unwrap_or_else(|| session.req_header().uri.path());
        let latency_ms = ctx
            .request_start
            .map(|s| s.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        let upstream_latency_str = ctx
            .upstream_start
            .map(|s| format!("{:.2}ms", s.elapsed().as_secs_f64() * 1000.0))
            .unwrap_or_else(|| "-".to_string());
        let final_status =
            ctx.upstream_status
                .unwrap_or(if ctx.short_circuited { 200 } else { 502 });
        let upstream_status_str = if ctx.short_circuited {
            "-".to_string()
        } else {
            ctx.upstream_status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".to_string())
        };

        let client_ip = ctx.client_ip.as_deref().unwrap_or("-");
        let method = session.req_header().method.as_str();
        let uri = session
            .req_header()
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or_else(|| session.req_header().uri.path());
        let route_id = ctx.route_id();

        let access_msg = if let Some(ref plugin) = ctx.short_circuit_plugin {
            let reason = ctx.short_circuit_reason.as_deref().unwrap_or("已短路拦截");
            format!(
                "[{}] {} - \"{} {}\" -> 命中路由:[{}] -> [短路拦截: {}] 原因:\"{}\" | 状态:{} | 耗时:{:.2}ms",
                ctx.request_id,
                client_ip,
                method,
                uri,
                route_id,
                plugin,
                reason,
                final_status,
                latency_ms
            )
        } else {
            format!(
                "[{}] {} - \"{} {}\" -> 命中路由:[{}] -> 转发目标:[{} @ {}] URI:\"{}\" | 状态:{}(上游:{}) | 耗时:{:.2}ms(上游:{})",
                ctx.request_id,
                client_ip,
                method,
                uri,
                route_id,
                target_service,
                target_peer,
                upstream_uri,
                final_status,
                upstream_status_str,
                latency_ms,
                upstream_latency_str
            )
        };

        let grpc_info = if let Some(grpc) = ctx.get_state::<galax_plugin::GrpcStatusState>() {
            if let Some(ref msg) = grpc.message {
                format!(" | gRPC状态:{} (\"{}\")", grpc.status, msg)
            } else {
                format!(" | gRPC状态:{}", grpc.status)
            }
        } else {
            String::new()
        };

        log::info!(target: "access", "{}{}", access_msg, grpc_info);
    }

    pub(crate) fn handle_fail_to_connect(
        &self,
        peer: &pingora::upstreams::peer::HttpPeer,
        ctx: &mut GatewayCtx,
        mut e: pingora::BError,
    ) -> pingora::BError {
        const MAX_CONNECT_RETRIES: u8 = 2;

        if ctx.upstream_retry_count < MAX_CONNECT_RETRIES
            && let Some(inst) = ctx.target_instance.take()
        {
            ctx.release_target_instance();
            ctx.upstream_retry_count += 1;
            let inst_id = inst.instance_id.clone();
            ctx.failed_instances.push(inst_id.clone());
            e.set_retry(true);
            log::warn!(
                "[{}] 连接上游节点 {} (instance_id={}) 失败，触发自动重试 ({}/{}): {:?}",
                ctx.request_id,
                peer._address,
                inst_id,
                ctx.upstream_retry_count,
                MAX_CONNECT_RETRIES,
                e
            );
        }
        e
    }

    pub(crate) async fn handle_fail_to_proxy(
        &self,
        session: &mut Session,
        e: &pingora::Error,
        ctx: &mut GatewayCtx,
    ) -> pingora::proxy::FailToProxy {
        if ctx.short_circuited {
            // 插件已在请求过滤阶段完整写完短路响应(如请求体大小限制/认证 401/
            // 限流 429/CORS 预检),短路响应由 respond_short_circuit 统一写出完整
            // Content-Length + end_of_stream,连接处于可复用状态(can_reuse_downstream: true)；
            // 若为响应体过滤阶段短路截断(response_body_truncated),下游已收到部分损坏流,
            // 必须强制关闭连接(can_reuse_downstream: false),防止 HTTP/1.1 长连接串流错位。
            let can_reuse = !ctx.response_body_truncated;
            return pingora::proxy::FailToProxy {
                error_code: 0,
                can_reuse_downstream: can_reuse,
            };
        }
        let target_service = Self::resolve_target_service(ctx);
        let (status_code, err_code, err_msg) = Self::classify_proxy_error(e, &target_service);

        // 捕获「响应头是否已到达」:
        // - 若上游从未响应(responded=false)，记录上游错误指标并将 upstream_status 置为 502/503/504；
        // - 若响应头已成功到达(responded=true)，保留上游真实状态码(如 200)，避免因下游断开被错误覆写为 502。
        let responded = ctx.upstream_status.is_some();

        if !responded {
            let error_type = match status_code {
                502 => "connect_upstream_failed",
                503 => "no_available_instance",
                504 => "upstream_timeout",
                _ => "internal_error",
            };
            metrics::UPSTREAM_ERRORS
                .with_label_values(&[ctx.route_id(), error_type])
                .inc();
            ctx.upstream_status = Some(status_code);
        }

        self.respond_proxy_error(session, ctx, status_code, err_code, &err_msg, responded)
            .await;

        // fail_to_proxy 回调:熔断器等插件把连接失败计入失败统计。
        // response_filter 阶段收不到此类错误,不回调则熔断器对
        // 上游宕机(连接层故障)永远统计不到失败。
        //
        // 回调语义收紧为「上游从未响应且错误源在上游侧」:
        // - responded=true(响应头已到达):response_filter 已记账,再回调会让
        //   同一请求在熔断器滑动窗口占两条记录,失败率被系统性双倍计;
        // - 下游侧错误(客户端上传/下载中断):不是上游失败,计入会把
        //   攻击者/慢客户端的断开行为转化为对合法流量的连带熔断。
        let plugins = ctx.plugins.clone();
        if let Some(ref plugins) = plugins {
            if !responded && !matches!(e.esource(), pingora::ErrorSource::Downstream) {
                for plugin in plugins.iter() {
                    if let Err(e) = plugin.on_proxy_error(ctx).await {
                        log::warn!("插件 [{}] on_proxy_error 执行失败: {:?}", plugin.name(), e);
                    }
                }
            }
        }

        // peer 选择期错误(路由缺失/无可用实例/LB 构建失败/DNS 解析失败/
        // 端口非法/MCP upstream 配置缺失或非法)全部发生在连接建立之前,
        // 下游连接未受影响,可安全复用;其余(上游连接失败/超时等)才需要断连。
        // 否则 502/503 风暴时每个请求都断连重连,进一步放大失败面。
        let can_reuse_downstream = matches!(
            e.etype(),
            pingora::ErrorType::Custom(super::proxy_err::NO_AVAILABLE_INSTANCE)
                | pingora::ErrorType::Custom(super::proxy_err::LOAD_BALANCER_ERROR)
                | pingora::ErrorType::Custom(super::proxy_err::ROUTE_MISSING)
                | pingora::ErrorType::Custom(super::proxy_err::DNS_RESOLVE_FAILED)
                | pingora::ErrorType::Custom(super::proxy_err::DNS_RESOLVE_TIMED_OUT)
                | pingora::ErrorType::Custom(super::proxy_err::INVALID_PORT)
                | pingora::ErrorType::Custom(super::proxy_err::INVALID_IPV6_LITERAL)
                | pingora::ErrorType::Custom(super::proxy_err::MCP_UPSTREAM_MISSING)
                | pingora::ErrorType::Custom(super::proxy_err::MCP_UPSTREAM_MUST_BE_LB_SERVICE)
                | pingora::ErrorType::Custom(super::proxy_err::MCP_UPSTREAM_CANNOT_BE_MCP_SCHEME)
                | pingora::ErrorType::Custom(super::proxy_err::MCP_ROUTE_DIRECT_PROXY_FORBIDDEN)
        );
        pingora::proxy::FailToProxy {
            error_code: status_code,
            can_reuse_downstream,
        }
    }

    /// 从 ctx 提取目标服务名,供错误响应与日志标注。
    fn resolve_target_service(ctx: &mut GatewayCtx) -> String {
        if let Some(state) = mcp::get_mcp_state(ctx) {
            return state
                .upstream_service
                .clone()
                .unwrap_or_else(|| "mcp".to_string());
        }
        ctx.matched_route
            .as_ref()
            .map(|r| match &r.target {
                UpstreamTarget::LoadBalance { service_name, .. } => service_name.clone(),
                UpstreamTarget::Direct { host, .. } => host.clone(),
                UpstreamTarget::Mcp => "mcp".to_string(),
            })
            .unwrap_or_else(|| "未知服务".to_string())
    }

    /// 将 Pingora 代理错误分类为 (HTTP 状态码, 错误码, 中文消息)。
    fn classify_proxy_error(
        e: &pingora::Error,
        target_service: &str,
    ) -> (u16, &'static str, String) {
        match e.esource() {
            // 上游读/写超时:上游存活但响应慢,语义是 504 而非 502("连接失败"误导排查)
            pingora::ErrorSource::Upstream
                if matches!(
                    e.etype(),
                    pingora::ErrorType::ReadTimedout
                        | pingora::ErrorType::WriteTimedout
                        | pingora::ErrorType::ConnectTimedout
                        | pingora::ErrorType::TLSHandshakeTimedout
                ) =>
            {
                (
                    504,
                    "UPSTREAM_TIMEOUT",
                    format!(
                        "访问上游服务 [{}] 超时,服务可能负载过高或网络异常",
                        target_service
                    ),
                )
            }
            pingora::ErrorSource::Upstream => (
                502,
                "CONNECT_UPSTREAM_FAILED",
                format!(
                    "连接上游服务 [{}] 失败，目标服务可能已下线或网络不可达",
                    target_service
                ),
            ),
            // 结构化的类型匹配,替代旧的 e.to_string().contains()——字符串匹配
            // 依赖 pingora Display 格式,升级改格式即静默把 503 变成 500。
            // peer.rs 用 Error::new_str("NoAvailableInstance") 构造,
            // 即 ErrorType::Custom("NoAvailableInstance")。
            _ if matches!(
                e.etype(),
                pingora::ErrorType::Custom(super::proxy_err::NO_AVAILABLE_INSTANCE)
            ) =>
            {
                (
                    503,
                    "NO_AVAILABLE_INSTANCE",
                    format!("服务 [{}] 当前没有可用的健康节点实例", target_service),
                )
            }
            // peer.rs 用 Error::new_str 构造的地址解析/端口校验错误:域名
            // 解析失败/超时、端口非法、裸 IPv6 字面量都属于「上游不可达或
            // 配置非法」,语义是 502 Bad Gateway 而非网关内部故障 500。
            _ if matches!(
                e.etype(),
                pingora::ErrorType::Custom(super::proxy_err::DNS_RESOLVE_FAILED)
                    | pingora::ErrorType::Custom(super::proxy_err::DNS_RESOLVE_TIMED_OUT)
                    | pingora::ErrorType::Custom(super::proxy_err::INVALID_PORT)
                    | pingora::ErrorType::Custom(super::proxy_err::INVALID_IPV6_LITERAL)
            ) =>
            {
                (
                    502,
                    "UPSTREAM_RESOLVE_FAILED",
                    format!(
                        "解析上游服务 [{}] 地址失败,请检查服务配置与 DNS 状态",
                        target_service
                    ),
                )
            }
            // MCP 服务 upstream 未配置或非合法 lb:// 负载均衡服务——均属配置错误，
            // 回 503 而非 500，避免误导运维排查方向。
            _ if matches!(
                e.etype(),
                pingora::ErrorType::Custom(super::proxy_err::MCP_UPSTREAM_MISSING)
                    | pingora::ErrorType::Custom(super::proxy_err::MCP_UPSTREAM_MUST_BE_LB_SERVICE)
                    | pingora::ErrorType::Custom(
                        super::proxy_err::MCP_UPSTREAM_CANNOT_BE_MCP_SCHEME
                    )
                    | pingora::ErrorType::Custom(
                        super::proxy_err::MCP_ROUTE_DIRECT_PROXY_FORBIDDEN
                    )
            ) =>
            {
                (
                    503,
                    "MCP_UPSTREAM_MISSING",
                    format!(
                        "MCP 服务 [{}] 的 upstream 未配置或必须为 lb:// 负载均衡服务",
                        target_service
                    ),
                )
            }
            _ => (
                500,
                "GATEWAY_INTERNAL_ERROR",
                format!("网关代理服务 [{}] 过程中遭遇内部异常", target_service),
            ),
        }
    }

    /// 按上下文(MCP vs 普通)构造并写回错误响应。
    async fn respond_proxy_error(
        &self,
        session: &mut Session,
        ctx: &mut GatewayCtx,
        status_code: u16,
        err_code: &str,
        err_msg: &str,
        responded: bool,
    ) {
        // 上游响应头已发往下游(响应体阶段失败):连接已进入流式转发,此时再写
        // 响应会把第二个响应头/错误 JSON 追加到已流式 body 末尾——普通 HTTP
        // 会产出畸形响应(CL 响应截断后不净关闭/chunked 追加垃圾块),MCP
        // Streamable 会得到"部分上游 body + JSON-RPC 错误"的非法 JSON 文档,
        // 客户端拿不到本意要给的干净 502/504。仅 MCP SSE 会话的错误推送安全
        // (走独立的 SSE GET 流),保留;响应写全部跳过。
        if responded {
            if let Some(state) = mcp::get_mcp_state(ctx) {
                if state.transport_mode == mcp::TransportMode::Sse {
                    let err = galax_mcp::JsonRpcError::new(
                        state.request_id.clone(),
                        galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
                        err_msg.to_string(),
                    );
                    if let Some(ref sid) = state.session_id {
                        if !self.session_registry.push_message(sid, &err) {
                            crate::metrics::MCP_SSE_DROPPED.inc();
                        }
                    }
                }
            }
            return;
        }

        if let Some(state) = mcp::get_mcp_state(ctx) {
            // JSON-RPC 2.0 规定:对通知(无 id 的请求)不得回发任何响应。
            // 成功路径(filter.rs)已按 is_notification 跳过包装,失败路径同样必须
            // 遵守——回发 id:null 的错误对象会被规范客户端当协议错误处理。
            if state.is_notification {
                log::warn!(
                    "MCP 通知类请求 [{:?}] 转发上游失败,按规范不回发错误响应: {err_msg}",
                    state.request_id
                );
                // 数据面错误响应同样附加 CORS 头:浏览器 MCP 客户端(fetch)
                // 读不到带 CORS 的错误响应时,只能看到网络错误而非协议错误。
                let headers = mcp::control::mcp_cors_headers(None);
                let _ = respond_short_circuit(session, 202, "", Some(headers)).await;
                return;
            }
            let err = galax_mcp::JsonRpcError::new(
                state.request_id.clone(),
                galax_mcp::jsonrpc::error_code::INTERNAL_ERROR,
                err_msg.to_string(),
            );
            if state.transport_mode == mcp::TransportMode::Sse {
                if let Some(ref sid) = state.session_id {
                    if !self.session_registry.push_message(sid, &err) {
                        crate::metrics::MCP_SSE_DROPPED.inc();
                    }
                }
                let headers = mcp::control::mcp_cors_headers(None);
                let _ = respond_short_circuit(session, 202, "", Some(headers)).await;
            } else {
                let err_body = serde_json::to_string(&err).unwrap_or_default();
                let headers = mcp::control::mcp_cors_headers(None);
                let _ = respond_short_circuit(session, 200, &err_body, Some(headers)).await;
            }
        } else {
            let err_body = GatewayErrorResponse::new_json(Some(err_code), "Gateway Error", err_msg);
            let _ = respond_short_circuit(session, status_code, &err_body, None).await;
        }
    }
}
