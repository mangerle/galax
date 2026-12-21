//! 请求生命周期收尾模块：指标回收、插件日志钩子、被动健康检查、OTLP Span 投递与结构化访问日志。

use std::time::{SystemTime, UNIX_EPOCH};

use galax_common::tap::{TapEvent, is_tap_sensitive_header};
use galax_plugin::PluginPhase;
use pingora::proxy::Session;

use super::access_log::access_log_uri;
use super::ctx::RequestLifecycle;
use crate::ProxyCtx;
use crate::engine::ProxyEngine;
use crate::metrics::GatewayMetrics;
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
        let recorded_elapsed_secs =
            Self::record_logging_metrics(&self.resources.metrics, session, ctx);
        Self::run_logging_plugins_and_passive_health(session, e, ctx);
        self.emit_trace_span(session, ctx);
        self.emit_tap_event(session, ctx);
        Self::emit_access_log(session, ctx, recorded_elapsed_secs);
    }

    /// 若当前存在活跃 `galaxctl tap` 订阅者，构造脱敏诊断事件并异步无阻塞广播。
    fn emit_tap_event(&self, session: &Session, ctx: &mut ProxyCtx) {
        if !self.resources.tap.has_subscribers() {
            return;
        }
        let Some(profiler) = ctx.take_tap_profiler() else {
            return;
        };
        let req = session.req_header();
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let total_us = ctx
            .request_start()
            .map(|t| t.elapsed().as_micros() as u64)
            .unwrap_or(0);
        let host = req
            .headers
            .get(http::header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut request_headers = Vec::with_capacity(req.headers.len().min(32));
        for (name, val) in req.headers.iter().take(32) {
            let lower = name.as_str();
            let display_val = if is_tap_sensitive_header(lower) {
                "***".to_string()
            } else {
                val.to_str().unwrap_or("<binary>").to_string()
            };
            request_headers.push((lower.to_string(), display_val));
        }

        let pq_str = req
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or_else(|| req.uri.path());
        let request_id = ctx.ensure_request_id().to_string();
        let event = TapEvent {
            timestamp_ms,
            request_id,
            method: req.method.as_str().to_string(),
            uri: access_log_uri(pq_str).into_owned(),
            host,
            client_ip: ctx.client_ip_display().to_string(),
            route_id: ctx.route_id().to_string(),
            upstream_service: ctx.target_service().to_string(),
            upstream_peer: ctx
                .target_instance()
                .map(|inst| format!("{}:{}", inst.ip, inst.port)),
            status: ctx.final_status(),
            short_circuit_plugin: ctx
                .lifecycle
                .short_circuit_plugin()
                .map(ToString::to_string),
            route_match_us: profiler.route_match_us,
            plugins: profiler.plugins,
            upstream_connect_us: profiler.upstream_connect_us,
            upstream_ttfb_us: profiler.upstream_ttfb_us,
            total_us,
            request_headers,
        };
        self.resources.tap.publish(event);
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
            trace_id: trace.trace_id_bytes(),
            span_id: trace.span_id_bytes(),
            parent_span_id: trace.parent_span_id_bytes(),
            start_time_unix_nano: trace.start_time_unix_nano(),
            end_time_unix_nano: current_unix_nanos(),
            method: method.to_string(),
            path: path.to_string(),
            status_code: ctx.final_status(),
            route_id: ctx.route_id().to_string(),
            upstream_service: ctx.target_service().to_string(),
            upstream_peer,
            retry_count: ctx.upstream_retry_count(),
            short_circuit_plugin: ctx.lifecycle.short_circuit_plugin(),
        };
        self.tracing.record_span(span);
    }

    /// 回收活跃连接计数并记录请求次数与端到端耗时指标，返回已采集耗时供访问日志复用。
    fn record_logging_metrics(
        metrics: &GatewayMetrics,
        session: &Session,
        ctx: &mut ProxyCtx,
    ) -> Option<f64> {
        if ctx.request_start().is_some() {
            metrics.active_requests.dec();
        }
        if ctx.lifecycle.ws_active_counted() {
            metrics.ws_active_connections.dec();
        }

        let method = session.req_header().method.as_str();
        let route = ctx.route_id();
        let metric_cache = ctx
            .matched_entry
            .as_ref()
            .map_or(&metrics.unmatched_metrics, |entry| &entry.payload.metrics);

        if !ctx.lifecycle.is_gateway_local_response() {
            let status = ctx.final_status();
            metric_cache.record_request(metrics, route, method, status);
        }
        if let Some(meta) = ctx.lifecycle.stream_abort_meta() {
            metric_cache.record_upstream_error(metrics, route, meta.metric_label);
        }

        // 长连接(WS/SSE GET)不记 REQUEST_DURATION，避免长连接时长扭曲直方图统计。
        if !ctx.is_websocket()
            && !ctx.lifecycle.is_long_connection()
            && let Some(start) = ctx.request_start()
        {
            let elapsed_duration = start.elapsed();
            metric_cache.observe_duration(metrics, route, method, elapsed_duration);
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
        ctx.with_plugin_ctx(|plugins, plugin_ctx| {
            for (slot, plugin) in plugins.phase_plugins(PluginPhase::Logging) {
                plugin_ctx.set_active_slot(slot);
                plugin.logging(session, plugin_ctx);
            }
        });

        if let Some(lb) = ctx.active_lb()
            && let Some(inst) = ctx.target_instance()
            && !ctx.lifecycle.is_gateway_local_response()
        {
            // 客户端断连或网关本地请求校验/配额短路不得计入上游故障，避免误熔断健康后端。
            let downstream_error =
                e.is_some_and(|err| matches!(err.esource(), pingora::ErrorSource::Downstream));
            let ok =
                (e.is_none() || downstream_error) && ctx.upstream_status().is_none_or(|s| s < 500);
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
        let req_id = ctx.request_id_display();
        let target_service = ctx.target_service();
        let target_peer = PeerDisplay(ctx.target_instance());
        let latency_ms = recorded_elapsed_secs
            .or_else(|| ctx.request_start().map(|s| s.elapsed().as_secs_f64()))
            .unwrap_or(0.0)
            * 1000.0;
        let upstream_latency_ms = ctx
            .upstream_start()
            .map(|s| s.elapsed().as_secs_f64() * 1000.0);
        let final_status = ctx.final_status();
        let upstream_status = if ctx.lifecycle.is_gateway_local_response() {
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
        let protocol_status = ctx.plugin.protocol_status();
        let grpc_status = protocol_status.map(|state| state.code);
        let grpc_message = protocol_status.and_then(|state| state.message.as_deref());
        let trace_id_buf = ctx.trace_ctx().map(|t| t.trace_id_hex());
        let span_id_buf = ctx.trace_ctx().map(|t| t.span_id_hex());
        let trace_id = trace_id_buf.as_ref().map(|h| h.as_str()).unwrap_or("-");
        let span_id = span_id_buf.as_ref().map(|h| h.as_str()).unwrap_or("-");

        match ctx.lifecycle() {
            RequestLifecycle::ShortCircuited(_) | RequestLifecycle::LocalResponded { .. } => {
                let plugin = ctx.lifecycle.short_circuit_plugin().unwrap_or("Gateway");
                let reason = ctx.lifecycle.short_circuit_reason().unwrap_or("已短路拦截");
                tracing::info!(
                    target: "access",
                    request_id = %req_id,
                    trace_id = %trace_id,
                    span_id = %span_id,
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
            RequestLifecycle::StreamAborted(meta) => {
                tracing::warn!(
                    target: "access",
                    request_id = %req_id,
                    trace_id = %trace_id,
                    span_id = %span_id,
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
                    "{}",
                    meta.message
                );
            }
            _ => {
                tracing::info!(
                    target: "access",
                    request_id = %req_id,
                    trace_id = %trace_id,
                    span_id = %span_id,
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
                    retry_count = ctx.upstream_retry_count(),
                    grpc_status = ?grpc_status,
                    grpc_message = ?grpc_message,
                    "请求代理完成"
                );
            }
        }
    }
}
