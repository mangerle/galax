use std::borrow::Cow;
use std::sync::atomic::{AtomicU8, Ordering};

use galax_config::AccessLogQueryPolicy;
use pingora::proxy::Session;

use crate::ProxyCtx;
use galax_router::UpstreamTarget;

use super::handler;
use super::metrics_labels::{metric_method_label, record_request};
use crate::engine::ProxyEngine;

const QUERY_POLICY_FULL: u8 = 0;
const QUERY_POLICY_REDACTED: u8 = 1;
const QUERY_POLICY_NONE: u8 = 2;
static ACCESS_LOG_QUERY_POLICY: AtomicU8 = AtomicU8::new(QUERY_POLICY_REDACTED);
const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "access_token",
    "api_key",
    "apikey",
    "auth",
    "authorization",
    "code",
    "credential",
    "jwt",
    "key",
    "password",
    "passwd",
    "secret",
    "sig",
    "signature",
    "token",
];

/// 配置访问日志 Query 参数记录策略。
pub fn set_access_log_query_policy(policy: AccessLogQueryPolicy) {
    let raw = match policy {
        AccessLogQueryPolicy::Full => QUERY_POLICY_FULL,
        AccessLogQueryPolicy::Redacted => QUERY_POLICY_REDACTED,
        AccessLogQueryPolicy::None => QUERY_POLICY_NONE,
    };
    ACCESS_LOG_QUERY_POLICY.store(raw, Ordering::Relaxed);
}

impl ProxyEngine {
    pub(crate) async fn handle_logging(
        &self,
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut ProxyCtx,
    ) {
        ctx.release_target_instance();
        if ctx.plugin.request_start.is_some() {
            ctx.metrics.active_requests.dec();
        }
        if ctx.plugin.has_incremented_ws_active {
            ctx.metrics.ws_active_connections.dec();
        }

        {
            let method = session.req_header().method.as_str();
            let route = ctx.route_id();

            if !ctx.plugin.short_circuited {
                // fail_to_proxy 已在 logging 前设置 upstream_status;
                // 但若 fail_to_proxy 自身写响应失败,upstream_status 可能仍为 None。
                // 回退 502 而非 0:status=0 是无意义标签,污染监控面板,
                // 502(Bad Gateway)是「上游无响应」最接近的语义。
                let status = ctx.plugin.upstream_status.unwrap_or(502);
                record_request(&ctx.metrics, route, method, status);
            }

            // 长连接(WS/SSE GET)不记 REQUEST_DURATION:连接时长语义不符,
            // 最坏 30 分钟全部落进上限 10s 直方图的 +Inf 桶,扭曲请求耗时统计。
            if !ctx.plugin.is_websocket && !ctx.plugin.is_long_connection {
                if let Some(start) = ctx.plugin.request_start {
                    let elapsed = start.elapsed().as_secs_f64();
                    // method 标签同样降基数:扩展方法归并为 "other"(见 metric_method_label)
                    ctx.metrics
                        .request_duration
                        .with_label_values(&[route, metric_method_label(method)])
                        .observe(elapsed);
                }
            }
        }

        if let Some(ref matched) = ctx.matched_entry {
            for entry in matched.data.plugins.logging_filters.iter() {
                ctx.plugin.set_active_slot(entry.slot);
                entry.plugin.logging(session, &mut ctx.plugin);
            }
        }

        // 被动健康检查结果上报（无异常且状态码 < 500 视为成功）
        if let Some(lb) = ctx.compiled_lb().and_then(|binding| binding.lb.as_ref())
            && let Some(ref inst) = ctx.plugin.target_instance
        {
            let ok = e.is_none() && ctx.plugin.upstream_status.is_none_or(|s| s < 500);
            lb.record_passive_outcome(&inst.instance_id, ok);
        }

        // 统一通过 tracing::info!(target: "access", ...) 结构化直出访问日志，
        // 使用借用切片与 Display 包装器实现零临时 String 分配。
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
        ctx.plugin.ensure_request_id();
        let req_id = ctx.plugin.request_id_str();
        let target_service = Self::resolve_target_service(ctx);
        let target_peer = PeerDisplay(ctx.plugin.target_instance.as_deref());
        let upstream_uri = ctx
            .plugin
            .upstream_uri
            .as_deref()
            .unwrap_or_else(|| session.req_header().uri.path());
        let latency_ms = ctx
            .plugin
            .request_start
            .map(|s| s.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        let upstream_latency_ms = ctx
            .plugin
            .upstream_start
            .map(|s| s.elapsed().as_secs_f64() * 1000.0);
        let final_status = ctx
            .plugin
            .upstream_status
            .unwrap_or(if ctx.plugin.short_circuited { 200 } else { 502 });
        let upstream_status = if ctx.plugin.short_circuited {
            None
        } else {
            ctx.plugin.upstream_status
        };

        let client_ip = ctx.plugin.client_ip_display();
        let method = session.req_header().method.as_str();
        let raw_uri = session
            .req_header()
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or_else(|| session.req_header().uri.path());
        let uri = access_log_uri(raw_uri);
        let upstream_uri = access_log_uri(upstream_uri);
        let route_id = ctx.route_id();
        let grpc_status = ctx.plugin.grpc_status.as_ref().map(|g| g.status);
        let grpc_message = ctx
            .plugin
            .grpc_status
            .as_ref()
            .and_then(|g| g.message.as_deref());

        if let Some(ref plugin) = ctx.plugin.short_circuit_plugin {
            let reason = ctx
                .plugin
                .short_circuit_reason
                .as_deref()
                .unwrap_or("已短路拦截");
            tracing::info!(
                target: "access",
                request_id = %req_id,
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
        } else {
            tracing::info!(
                target: "access",
                request_id = %req_id,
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
                grpc_status = ?grpc_status,
                grpc_message = ?grpc_message,
                "请求代理完成"
            );
        }
    }

    pub(crate) fn handle_fail_to_connect(
        &self,
        peer: &pingora::upstreams::peer::HttpPeer,
        ctx: &mut ProxyCtx,
        mut e: pingora::BError,
    ) -> pingora::BError {
        const MAX_CONNECT_RETRIES: u8 = 2;

        if ctx.upstream_retry_count < MAX_CONNECT_RETRIES
            && let Some(inst) = ctx.plugin.target_instance.take()
        {
            if let Some(lb) = ctx.compiled_lb().and_then(|binding| binding.lb.as_ref()) {
                lb.record_passive_outcome(&inst.instance_id, false);
            }
            ctx.release_target_instance();
            ctx.upstream_retry_count += 1;
            let inst_id = inst.instance_id.clone();
            ctx.push_failed_instance(inst_id.clone());
            e.set_retry(true);
            let req_id = ctx.plugin.ensure_request_id().to_string();
            log::warn!(
                "[{}] 连接上游节点 {} (instance_id={}) 失败，触发自动重试 ({}/{}): {:?}",
                req_id,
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
        ctx: &mut ProxyCtx,
    ) -> pingora::proxy::FailToProxy {
        if ctx.plugin.short_circuited {
            // 插件已在请求过滤阶段完整写完短路响应(如请求体大小限制/认证 401/
            // 限流 429/CORS 预检),短路响应由 respond_short_circuit 统一写出完整
            // Content-Length + end_of_stream,连接处于可复用状态(can_reuse_downstream: true)；
            // 若为响应体过滤阶段短路截断(response_body_truncated),下游已收到部分损坏流,
            // 必须强制关闭连接(can_reuse_downstream: false),防止 HTTP/1.1 长连接串流错位。
            let can_reuse = !ctx.plugin.response_body_truncated;
            return pingora::proxy::FailToProxy {
                error_code: 0,
                can_reuse_downstream: can_reuse,
            };
        }
        let target_service = Self::resolve_target_service(ctx).to_string();
        let (status_code, err_code, err_msg) = Self::classify_proxy_error(e, &target_service);

        // 捕获「响应头是否已到达」:
        // - 若上游从未响应(responded=false)，记录上游错误指标并将 upstream_status 置为 502/503/504；
        // - 若响应头已成功到达(responded=true)，保留上游真实状态码(如 200)，避免因下游断开被错误覆写为 502。
        let responded = ctx.plugin.upstream_status.is_some();

        if !responded {
            let error_type = match status_code {
                502 => "connect_upstream_failed",
                503 => "no_available_instance",
                504 => "upstream_timeout",
                _ => "internal_error",
            };
            ctx.metrics
                .upstream_errors
                .with_label_values(&[ctx.route_id(), error_type])
                .inc();
            ctx.plugin.upstream_status = Some(status_code);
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
        if !responded
            && !matches!(e.esource(), pingora::ErrorSource::Downstream)
            && let Some(ref matched) = ctx.matched_entry
        {
            for entry in matched.data.plugins.on_proxy_error_filters.iter() {
                ctx.plugin.set_active_slot(entry.slot);
                if let Err(e) = entry.plugin.on_proxy_error(&mut ctx.plugin) {
                    log::warn!(
                        "插件 [{}] on_proxy_error 执行失败: {:?}",
                        entry.plugin.name(),
                        e
                    );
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
                handler::ProxyErrorInfo {
                    status_code,
                    err_code,
                    err_msg,
                    responded,
                },
            )
            .await
    }
}

/// 按启动配置策略转换访问日志中的路径与 Query。
fn access_log_uri(path_and_query: &str) -> Cow<'_, str> {
    let Some((path, query)) = path_and_query.split_once('?') else {
        return Cow::Borrowed(path_and_query);
    };
    match ACCESS_LOG_QUERY_POLICY.load(Ordering::Relaxed) {
        QUERY_POLICY_FULL => Cow::Borrowed(path_and_query),
        QUERY_POLICY_NONE => Cow::Borrowed(path),
        _ => Cow::Owned(format!("{path}?{}", redact_query(query))),
    }
}

/// 对敏感 Query 键值脱敏，保留参数顺序和非敏感参数原文。
fn redact_query(query: &str) -> String {
    let mut redacted = String::with_capacity(query.len());
    for (index, pair) in query.split('&').enumerate() {
        if index > 0 {
            redacted.push('&');
        }
        let (raw_key, _) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_key = galax_common::url_util::percent_decode(raw_key);
        if SENSITIVE_QUERY_KEYS
            .iter()
            .any(|sensitive| decoded_key.trim().eq_ignore_ascii_case(sensitive))
        {
            redacted.push_str(raw_key);
            redacted.push_str("=******");
        } else {
            redacted.push_str(pair);
        }
    }
    redacted
}

#[cfg(test)]
mod tests {
    use super::*;

    static QUERY_POLICY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn redacted_policy_masks_sensitive_and_encoded_keys() {
        let _guard = QUERY_POLICY_TEST_LOCK.lock().expect("测试锁不得中毒");
        set_access_log_query_policy(AccessLogQueryPolicy::Redacted);
        let uri = access_log_uri("/api?token=secret&name=alice&to%6Ben=abc&empty=");
        assert_eq!(uri, "/api?token=******&name=alice&to%6Ben=******&empty=");
    }

    #[test]
    fn none_policy_drops_query_but_keeps_path() {
        let _guard = QUERY_POLICY_TEST_LOCK.lock().expect("测试锁不得中毒");
        set_access_log_query_policy(AccessLogQueryPolicy::None);
        assert_eq!(access_log_uri("/api?token=secret"), "/api");
    }

    #[test]
    fn full_policy_preserves_query() {
        let _guard = QUERY_POLICY_TEST_LOCK.lock().expect("测试锁不得中毒");
        set_access_log_query_policy(AccessLogQueryPolicy::Full);
        assert_eq!(
            access_log_uri("/api?token=secret&name=alice"),
            "/api?token=secret&name=alice"
        );
    }
}
