use galax_plugin::impls::grpc::GrpcStatusState;
use galax_plugin::{PluginCtx, PluginPhase};
use pingora::proxy::Session;

use crate::ProxyCtx;
use galax_model::UpstreamTarget;

use super::access_log::access_log_uri;
use super::ctx::{LocalStaticPhase, RequestLifecycle};
use super::executor::ProxyErrorInfo;
use super::proxy_err;
use super::retry::RetryTrigger;
use crate::engine::ProxyEngine;
use crate::otlp_exporter::GatewaySpan;
use crate::tracing_ctx::current_unix_nanos;

impl ProxyEngine {
    /// 请求生命周期收尾：释放节点引用、记录指标、执行日志钩子与访问日志（纯同步无挂起）。
    pub(crate) fn handle_logging(
        &self,
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut ProxyCtx,
    ) {
        ctx.release_target_instance();
        let recorded_elapsed_secs = Self::record_logging_metrics(session, ctx);
        Self::run_logging_plugins_and_passive_health(session, e, ctx);
        self.emit_trace_span(session, ctx);
        Self::emit_access_log(session, ctx, recorded_elapsed_secs);
    }

    /// 当链路追踪开启、配置了 OTLP 导出器且当前请求被采样时，非阻塞投递已完成 Span。
    fn emit_trace_span(&self, session: &Session, ctx: &ProxyCtx) {
        if !self.tracing.has_exporter() {
            return;
        }
        let Some(trace) = ctx.trace_ctx() else {
            return;
        };
        if !trace.is_sampled() {
            return;
        }
        let method = session.req_header().method.as_str();
        let path = session.req_header().uri.path();
        let upstream_peer = ctx
            .target_instance()
            .map(|inst| format!("{}:{}", inst.ip, inst.port));
        let span = GatewaySpan {
            trace_id: trace.trace_id_hex(),
            span_id: trace.span_id_hex(),
            parent_span_id: trace.parent_span_id_hex(),
            name: format!("{method} {path}"),
            start_time_unix_nano: trace.start_time_unix_nano(),
            end_time_unix_nano: current_unix_nanos(),
            method: method.to_string(),
            path: path.to_string(),
            status_code: ctx.final_status(),
            route_id: ctx.route_id().to_string(),
            upstream_service: Self::resolve_target_service(ctx).to_string(),
            upstream_peer,
            retry_count: ctx.upstream_retry_count,
            short_circuit_plugin: ctx.short_circuit_plugin(),
        };
        self.tracing.record_span(span);
    }

    /// 回收活跃连接计数并记录请求次数与端到端耗时指标，返回已采集耗时供访问日志复用。
    fn record_logging_metrics(session: &Session, ctx: &mut ProxyCtx) -> Option<f64> {
        if ctx.request_start().is_some() {
            ctx.metrics.active_requests.dec();
        }
        if ctx.ws_active_counted() {
            ctx.metrics.ws_active_connections.dec();
        }

        let method = session.req_header().method.as_str();
        let route = ctx.route_id();
        let metric_cache = ctx
            .matched_entry
            .as_ref()
            .map_or(&ctx.metrics.unmatched_metrics, |entry| {
                &entry.payload.metrics
            });

        if !ctx.is_gateway_local_response() {
            // fail_to_proxy 已在 logging 前设置 upstream_status;
            // 但若 fail_to_proxy 自身写响应失败,upstream_status 可能仍为 None。
            // 回退 502 而非 0:status=0 是无意义标签,污染监控面板,
            // 502(Bad Gateway)是「上游无响应」最接近的语义。
            let status = ctx.final_status();
            metric_cache.record_request(&ctx.metrics, route, method, status);
        }
        if ctx.is_stream_aborted() {
            metric_cache.record_upstream_error(&ctx.metrics, route, "static_stream_error");
        }

        // 长连接(WS/SSE GET)不记 REQUEST_DURATION:连接时长语义不符,
        // 最坏 30 分钟全部落进上限 10s 直方图的 +Inf 桶,扭曲请求耗时统计。
        if !ctx.is_websocket()
            && !ctx.is_long_connection()
            && let Some(start) = ctx.request_start()
        {
            let elapsed_duration = start.elapsed();
            metric_cache.observe_duration(&ctx.metrics, route, method, elapsed_duration);
            return Some(elapsed_duration.as_secs_f64());
        }
        None
    }

    /// 执行插件日志钩子并将本次代理结果上报至被动健康检查。
    fn run_logging_plugins_and_passive_health(
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut ProxyCtx,
    ) {
        {
            let ProxyCtx {
                core,
                plugin: plugin_state,
                matched_entry,
                ..
            } = &mut *ctx;
            if let Some(matched) = matched_entry.as_ref() {
                let mut plugin_ctx =
                    PluginCtx::new(ProxyCtx::build_view(core, Some(matched)), plugin_state);
                for (slot, plugin) in matched.payload.plugins.phase_plugins(PluginPhase::Logging) {
                    plugin_ctx.set_active_slot(slot);
                    plugin.logging(session, &mut plugin_ctx);
                }
            }
        }

        if let Some(lb) = ctx.active_lb()
            && let Some(inst) = ctx.target_instance()
        {
            let ok = e.is_none() && ctx.upstream_status().is_none_or(|s| s < 500);
            lb.record_passive_outcome(&inst.instance_id, ok);
        }
    }

    /// 统一通过 `tracing::info!(target: "access", ...)` 输出结构化访问日志，
    /// 使用借用切片与 Display 包装器实现零临时 String 分配。
    fn emit_access_log(session: &Session, ctx: &mut ProxyCtx, recorded_elapsed_secs: Option<f64>) {
        if !tracing::enabled!(target: "access", tracing::Level::INFO) {
            return;
        }
        struct PeerDisplay<'a>(Option<&'a galax_model::ServiceInstance>);
        impl std::fmt::Display for PeerDisplay<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self.0 {
                    Some(inst) => write!(f, "{}:{}", inst.ip, inst.port),
                    None => f.write_str("-"),
                }
            }
        }
        ctx.ensure_request_id();
        let req_id = ctx.request_id_str();
        let target_service = Self::resolve_target_service(ctx);
        let target_peer = PeerDisplay(ctx.target_instance());
        let latency_ms = recorded_elapsed_secs
            .or_else(|| ctx.request_start().map(|s| s.elapsed().as_secs_f64()))
            .unwrap_or(0.0)
            * 1000.0;
        let upstream_latency_ms = ctx
            .upstream_start()
            .map(|s| s.elapsed().as_secs_f64() * 1000.0);
        let final_status = ctx.final_status();
        let upstream_status = if ctx.is_gateway_local_response() {
            None
        } else {
            ctx.upstream_status()
        };

        let client_ip = ctx.client_ip_display();
        let method = session.req_header().method.as_str();
        let raw_uri = session
            .req_header()
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or_else(|| session.req_header().uri.path());
        let uri = access_log_uri(raw_uri);
        let upstream_uri = uri.as_ref();
        let route_id = ctx.route_id();
        let grpc_status_state = ctx.plugin.extension::<GrpcStatusState>();
        let grpc_status = grpc_status_state.map(|state| state.status());
        let grpc_message = grpc_status_state.and_then(|state| state.message());
        let trace_id = ctx.trace_ctx().map(|t| t.trace_id_hex());
        let span_id = ctx.trace_ctx().map(|t| t.span_id_hex());

        match ctx.lifecycle() {
            RequestLifecycle::ShortCircuited(_) | RequestLifecycle::McpControl { .. } => {
                let plugin = ctx.short_circuit_plugin().unwrap_or("Gateway");
                let reason = ctx.short_circuit_reason().unwrap_or("已短路拦截");
                tracing::info!(
                    target: "access",
                    request_id = %req_id,
                    trace_id = %trace_id.as_deref().unwrap_or("-"),
                    span_id = %span_id.as_deref().unwrap_or("-"),
                    client_ip = %client_ip,
                    method = %method,
                    uri = %uri,
                    route_id = %route_id,
                    short_circuit_plugin = %plugin,
                    short_circuit_reason = %reason,
                    status = final_status,
                    latency_ms = latency_ms,
                    grpc_status = ?grpc_status,
                    grpc_message = ?grpc_message,
                    "请求已短路拦截"
                );
            }
            RequestLifecycle::StreamAborted => {
                tracing::warn!(
                    target: "access",
                    request_id = %req_id,
                    trace_id = %trace_id.as_deref().unwrap_or("-"),
                    span_id = %span_id.as_deref().unwrap_or("-"),
                    client_ip = %client_ip,
                    method = %method,
                    uri = %uri,
                    route_id = %route_id,
                    target_service = %target_service,
                    target_peer = %target_peer,
                    upstream_uri = %upstream_uri,
                    status = final_status,
                    upstream_status = ?upstream_status,
                    latency_ms = latency_ms,
                    upstream_latency_ms = ?upstream_latency_ms,
                    stream_error = true,
                    "静态响应流式传输异常中断"
                );
            }
            _ => {
                tracing::info!(
                    target: "access",
                    request_id = %req_id,
                    trace_id = %trace_id.as_deref().unwrap_or("-"),
                    span_id = %span_id.as_deref().unwrap_or("-"),
                    client_ip = %client_ip,
                    method = %method,
                    uri = %uri,
                    route_id = %route_id,
                    target_service = %target_service,
                    target_peer = %target_peer,
                    upstream_uri = %upstream_uri,
                    status = final_status,
                    upstream_status = ?upstream_status,
                    latency_ms = latency_ms,
                    upstream_latency_ms = ?upstream_latency_ms,
                    retry_count = ctx.upstream_retry_count,
                    grpc_status = ?grpc_status,
                    grpc_message = ?grpc_message,
                    "请求代理完成"
                );
            }
        }
    }

    /// 上游响应头刚到达时的状态码重试门控（在写回下游前触发，避免污染已发响应）。
    pub(crate) fn handle_upstream_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut pingora::http::ResponseHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        let policy = ctx.effective_retry_policy();
        if !policy.has_status_retry() || session.as_ref().retry_buffer_truncated() {
            return Ok(());
        }
        let status = upstream_response.status.as_u16();
        let method = session.req_header().method.as_str();
        let elapsed = ctx
            .request_start()
            .map(|start| start.elapsed())
            .unwrap_or_default();
        if policy
            .decide_retry(
                RetryTrigger::Status(status),
                method,
                ctx.upstream_retry_count,
                elapsed,
            )
            .is_some()
        {
            ctx.set_retry_status_code(status);
            return Err(pingora::Error::new_str(proxy_err::RETRY_ON_STATUS));
        }
        // gRPC Trailers-Only 响应头携带 grpc-status（HTTP 200 但业务失败）时按 gRPC 重试策略触发
        if let Some(grpc_code) = upstream_response
            .headers
            .get("grpc-status")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u8>().ok())
            && policy
                .decide_retry(
                    RetryTrigger::GrpcStatus(grpc_code),
                    method,
                    ctx.upstream_retry_count,
                    elapsed,
                )
                .is_some()
        {
            ctx.set_retry_grpc_status_code(grpc_code);
            return Err(pingora::Error::new_str(proxy_err::RETRY_ON_STATUS));
        }
        Ok(())
    }

    /// 统一执行一次允许重试后的状态迁移：被动健康扣分、排除失败实例、记录退避并递增次数。
    fn commit_retry_attempt(
        ctx: &mut ProxyCtx,
        peer: &pingora::upstreams::peer::HttpPeer,
        backoff: std::time::Duration,
        max_retries: u8,
        reason: &str,
    ) {
        let inst_id = if let Some(inst) = ctx.take_target_instance() {
            if let Some(lb) = ctx.active_lb() {
                lb.record_passive_outcome(&inst.instance_id, false);
            }
            ctx.release_target_instance();
            let id = inst.instance_id.clone();
            ctx.push_failed_instance(id.clone());
            Some(id)
        } else {
            ctx.release_target_instance();
            None
        };
        ctx.upstream_retry_count = ctx.upstream_retry_count.saturating_add(1);
        ctx.set_pending_retry_backoff(backoff);
        let req_id = ctx.ensure_request_id().to_string();
        log::warn!(
            "[{}] 上游节点 {} (instance_id={}) {}，触发第 {}/{} 次重试 (backoff={}ms)",
            req_id,
            peer._address,
            inst_id.as_deref().unwrap_or("-"),
            reason,
            ctx.upstream_retry_count,
            max_retries,
            backoff.as_millis()
        );
    }

    pub(crate) fn handle_fail_to_connect(
        &self,
        session: &mut Session,
        peer: &pingora::upstreams::peer::HttpPeer,
        ctx: &mut ProxyCtx,
        mut e: pingora::BError,
    ) -> pingora::BError {
        let method = session.req_header().method.as_str();
        let elapsed = ctx
            .request_start()
            .map(|start| start.elapsed())
            .unwrap_or_default();
        let decision = {
            let policy = ctx.effective_retry_policy();
            policy
                .decide_retry(
                    RetryTrigger::Connect,
                    method,
                    ctx.upstream_retry_count,
                    elapsed,
                )
                .map(|backoff| (backoff, policy.max_retries()))
        };

        if let Some((backoff, max_retries)) = decision
            && ctx.target_instance().is_some()
        {
            Self::commit_retry_attempt(ctx, peer, backoff, max_retries, "建连失败");
            e.set_retry(true);
        } else {
            e.set_retry(false);
        }
        e
    }

    /// 代理过程错误与状态码/超时重试评估。
    pub(crate) fn handle_error_while_proxy(
        &self,
        peer: &pingora::upstreams::peer::HttpPeer,
        session: &mut Session,
        mut e: pingora::BError,
        ctx: &mut ProxyCtx,
        client_reused: bool,
    ) -> pingora::BError {
        if session.as_ref().retry_buffer_truncated() {
            e.set_retry(false);
            return e;
        }
        let method = session.req_header().method.as_str();
        let elapsed = ctx
            .request_start()
            .map(|start| start.elapsed())
            .unwrap_or_default();

        let (trigger, reason) = if matches!(
            e.etype(),
            pingora::ErrorType::Custom(proxy_err::RETRY_ON_STATUS)
        ) {
            if let Some(grpc_code) = ctx.take_retry_grpc_status_code() {
                (
                    RetryTrigger::GrpcStatus(grpc_code),
                    format!("返回可重试 gRPC 状态码 {grpc_code}"),
                )
            } else if let Some(status) = ctx.take_retry_status_code() {
                (
                    RetryTrigger::Status(status),
                    format!("返回可重试状态码 {status}"),
                )
            } else {
                e.set_retry(false);
                return e;
            }
        } else if matches!(e.esource(), pingora::ErrorSource::Upstream)
            && matches!(
                e.etype(),
                pingora::ErrorType::ReadTimedout | pingora::ErrorType::WriteTimedout
            )
        {
            (RetryTrigger::Timeout, "代理读写超时".to_string())
        } else if client_reused && matches!(e.retry, pingora::RetryType::ReusedOnly) {
            (
                RetryTrigger::ReusedConnection,
                "复用上游连接失效".to_string(),
            )
        } else {
            e.set_retry(false);
            return e;
        };

        let decision = {
            let policy = ctx.effective_retry_policy();
            policy
                .decide_retry(trigger, method, ctx.upstream_retry_count, elapsed)
                .map(|backoff| (backoff, policy.max_retries()))
        };
        if let Some((backoff, max_retries)) = decision {
            Self::commit_retry_attempt(ctx, peer, backoff, max_retries, &reason);
            e.set_retry(true);
        } else {
            e.set_retry(false);
        }
        e
    }

    pub(crate) async fn handle_fail_to_proxy(
        &self,
        session: &mut Session,
        e: &pingora::Error,
        ctx: &mut ProxyCtx,
    ) -> pingora::proxy::FailToProxy {
        match ctx.lifecycle() {
            RequestLifecycle::StreamAborted
            | RequestLifecycle::LocalStatic(LocalStaticPhase::Committed) => {
                // 本地响应头已写出后失败（多为下游中断或文件截断），不能再拼装错误响应；
                // 关闭连接防止半截流进入复用连接池造成串流。
                return pingora::proxy::FailToProxy {
                    error_code: 0,
                    can_reuse_downstream: false,
                };
            }
            RequestLifecycle::ShortCircuited(phase) => {
                // 短路响应已由网关完整写出（或响应体截断），错误仅用于终止 Pingora 流程：
                // 完整响应可复用连接；截断响应下游已收到部分损坏流，必须强制关闭连接。
                return pingora::proxy::FailToProxy {
                    error_code: 0,
                    can_reuse_downstream: !phase.truncated,
                };
            }
            RequestLifecycle::McpControl { .. } => {
                // MCP 控制面本地响应（含 SSE 握手）写回失败时可能已写出部分流，异常关闭连接。
                return pingora::proxy::FailToProxy {
                    error_code: 0,
                    can_reuse_downstream: false,
                };
            }
            _ => {}
        }
        let target_service = Self::resolve_target_service(ctx).to_string();
        let (status_code, err_code, err_msg) = Self::classify_proxy_error(e, &target_service);

        // 捕获「响应头是否已到达」:
        // - 若上游从未响应(responded=false)，记录上游错误指标并将 upstream_status 置为 502/503/504；
        // - 若响应头已成功到达(responded=true)，保留上游真实状态码(如 200)，避免因下游断开被错误覆写为 502。
        let responded = ctx.upstream_status().is_some();

        if !responded {
            let error_type = match status_code {
                502 => "connect_upstream_failed",
                503 => "no_available_instance",
                504 => "upstream_timeout",
                _ => "internal_error",
            };
            let metric_cache = ctx
                .matched_entry
                .as_ref()
                .map_or(&ctx.metrics.unmatched_metrics, |entry| {
                    &entry.payload.metrics
                });
            metric_cache.record_upstream_error(&ctx.metrics, ctx.route_id(), error_type);
            ctx.set_upstream_status(status_code);
        }

        if let Err(error) = self
            .respond_proxy_error(session, ctx, status_code, err_code, &err_msg, responded)
            .await
        {
            log::error!(
                "网关代理错误响应写回失败 [route={}]: {:?}",
                ctx.route_id(),
                error
            );
        }

        // fail_to_proxy 回调:熔断器等插件把连接失败计入失败统计。
        // response_filter 阶段收不到此类错误,不回调则熔断器对
        // 上游宕机(连接层故障)永远统计不到失败。
        //
        // 回调语义收紧为「上游从未响应且错误源在上游侧」:
        // - responded=true(响应头已到达):response_filter 已记账,再回调会让
        //   同一请求在熔断器滑动窗口占两条记录,失败率被系统性双倍计;
        // - 下游侧错误(客户端上传/下载中断):不是上游失败,计入会把
        //   攻击者/慢客户端的断开行为转化为对合法流量的连带熔断。
        if !responded && !matches!(e.esource(), pingora::ErrorSource::Downstream) {
            let ProxyCtx {
                core,
                plugin: plugin_state,
                matched_entry,
                ..
            } = &mut *ctx;
            if let Some(matched) = matched_entry.as_ref() {
                let mut plugin_ctx =
                    PluginCtx::new(ProxyCtx::build_view(core, Some(matched)), plugin_state);
                for (slot, plugin) in matched
                    .payload
                    .plugins
                    .phase_plugins(PluginPhase::OnProxyError)
                {
                    plugin_ctx.set_active_slot(slot);
                    if let Err(e) = plugin.on_proxy_error(&mut plugin_ctx) {
                        log::warn!("插件 [{}] on_proxy_error 执行失败: {:?}", plugin.name(), e);
                    }
                }
            }
        }

        // peer 选择期错误(路由缺失/无可用实例/LB 构建失败/DNS 解析失败/
        // 端口非法/插件选点失败/MCP upstream 配置缺失或非法)全部发生在连接建立之前,
        // 下游连接未受影响,可安全复用;其余(上游连接失败/超时等)才需要断连。
        let can_reuse_downstream = matches!(
            e.etype(),
            pingora::ErrorType::Custom(super::proxy_err::NO_AVAILABLE_INSTANCE)
                | pingora::ErrorType::Custom(super::proxy_err::LOAD_BALANCER_ERROR)
                | pingora::ErrorType::Custom(super::proxy_err::PLUGIN_UPSTREAM_PEER_FILTER_ERROR)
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

    /// 从 ctx 提取目标服务名,供错误响应与日志标注（零分配借用）。
    fn resolve_target_service(ctx: &ProxyCtx) -> &str {
        if let Some(state) = ctx.mcp_ctx() {
            return state.upstream_service.as_deref().unwrap_or("mcp");
        }
        ctx.route()
            .map(|r| match &r.target {
                UpstreamTarget::LoadBalance { service_name, .. } => service_name.as_str(),
                UpstreamTarget::Direct { host, .. } => host.as_str(),
                UpstreamTarget::Mcp => "mcp",
                UpstreamTarget::Static { site_id } => site_id.as_str(),
            })
            .unwrap_or("未知服务")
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

    /// 按上下文(MCP vs 普通)策略分派写回错误响应。
    async fn respond_proxy_error(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        status_code: u16,
        err_code: &str,
        err_msg: &str,
        responded: bool,
    ) -> pingora::Result<()> {
        ctx.route_executor()
            .respond_proxy_error(
                self,
                session,
                ctx,
                ProxyErrorInfo {
                    status_code,
                    err_code,
                    err_msg,
                    responded,
                },
            )
            .await
    }
}
