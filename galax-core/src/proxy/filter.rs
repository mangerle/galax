use std::borrow::Cow;
use std::sync::Arc;
use std::time::Instant;

use log::{debug, error};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;

use crate::ProxyCtx;
use galax_plugin::GatewayPlugin;

use super::handler;
use super::metrics_labels::{metric_status_label, record_request};
use super::path::rewrite_path;
use super::plugin_runner::{RequestPluginOutcome, run_request_filters};
use crate::engine::{LifecycleState, ProxyEngine};
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use galax_model::url_util::{contains_encoded_path_traversal, is_clean_path, normalize_path};

/// 统一记录一次成功写出的网关短路响应。
///
/// 指标必须由所有短路入口共用，避免插件、路由、生命周期等路径各自决定是否记账，
/// 导致部分请求在监控中完全不可见。
pub(crate) fn record_short_circuit(ctx: &ProxyCtx, session: &Session, source: &str, status: u16) {
    let route_id = ctx.route_id();
    let method = session.req_header().method.as_str();
    let status_str = metric_status_label(status);
    ctx.metrics
        .plugin_short_circuits
        .with_label_values(&[route_id, source, status_str])
        .inc();
    if let Some(ref entry) = ctx.matched_entry {
        entry
            .data
            .metrics
            .record_request(&ctx.metrics, route_id, method, status);
    } else {
        record_request(&ctx.metrics, route_id, method, status);
    }
}

/// 记录插件触发的短路响应。
pub(crate) fn record_plugin_short_circuit(
    ctx: &ProxyCtx,
    session: &Session,
    plugin: &dyn GatewayPlugin,
    status: u16,
) {
    record_short_circuit(ctx, session, plugin.name(), status);
}

impl ProxyEngine {
    pub(crate) async fn handle_early_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        ctx.plugin.request_start = Some(Instant::now());
        ctx.metrics.active_requests.inc();

        // 1. 仅当请求头已携带跟踪 ID 时记录，否则延后至实际消费（日志/错误追踪）时惰性生成
        if let Some(req_id) = session
            .req_header()
            .headers
            .get("x-request-id")
            .or_else(|| session.req_header().headers.get("x-trace-id"))
            .and_then(|v| v.to_str().ok())
        {
            ctx.plugin.set_request_id(req_id.to_string());
        }

        // 2. 提取客户端真实 IP 地址（优先使用栈上 IpAddr，零堆分配）
        if let Some(ip) = session
            .client_addr()
            .and_then(|addr| addr.as_inet())
            .map(|inet| inet.ip())
        {
            ctx.plugin.set_client_ip_addr(ip);
        } else if let Some(raw_ip) = session
            .req_header()
            .headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(ip) = raw_ip.parse::<std::net::IpAddr>() {
                ctx.plugin.set_client_ip_addr(ip);
            } else {
                ctx.plugin.set_client_ip_raw(raw_ip.to_string());
            }
        }

        let headers = &session.req_header().headers;
        ctx.plugin.has_auth_credentials = headers.contains_key(http::header::AUTHORIZATION)
            || headers.contains_key(http::header::COOKIE);
        Ok(())
    }

    pub(crate) async fn handle_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        let unavailable = match self.lifecycle_state() {
            LifecycleState::Ready => None,
            LifecycleState::Starting => Some((
                "网关尚未就绪",
                "网关控制面尚未完成配置提交，当前拒绝数据面流量",
            )),
            LifecycleState::Draining => {
                Some(("网关正在停机", "网关正在优雅停机，当前拒绝新的数据面请求"))
            }
            LifecycleState::Failed => Some((
                "网关控制面故障",
                "网关控制面处于故障状态，当前拒绝数据面流量",
            )),
        };
        if let Some((reason, message)) = unavailable {
            let body = GatewayErrorResponse::new_json(None, "Service Unavailable", message);
            ctx.plugin.mark_short_circuit(
                503,
                Some("ControlPlane"),
                Some(Cow::Owned(reason.to_string())),
            );
            respond_short_circuit(session, 503, body, None).await?;
            record_short_circuit(ctx, session, "ControlPlane", 503);
            return Ok(true);
        }

        // 路径规范化防护 (SEC-1):
        // 遵循 RFC 3986 消除点段（/../、/./）与多重斜杠，防止路径遍历绕过路由匹配与鉴权插件。
        // 绝大多数干净路径直接由单次字节扫描 `is_clean_path` 零分配放行，跳过多遍扫描。
        let raw_path = session.req_header().uri.path();
        if !is_clean_path(raw_path) {
            let normalized = normalize_path(raw_path);
            if contains_encoded_path_traversal(normalized.as_ref()) {
                log::warn!(
                    "请求路径包含编码路径穿越或编码分隔符，已按安全策略拒绝: {}",
                    raw_path
                );
                return self.respond_invalid_uri(session, ctx).await;
            }
            if normalized.as_ref() != raw_path {
                let mut parts = session.req_header().uri.clone().into_parts();
                let new_pq_str =
                    if let Some(query) = parts.path_and_query.as_ref().and_then(|pq| pq.query()) {
                        format!("{}?{}", normalized, query)
                    } else {
                        normalized.into_owned()
                    };
                let pq: http::uri::PathAndQuery = match new_pq_str.parse() {
                    Ok(pq) => pq,
                    Err(e) => {
                        log::warn!("路径规范化后解析 PathAndQuery 失败: {:?}", e);
                        return self.respond_invalid_uri(session, ctx).await;
                    }
                };
                parts.path_and_query = Some(pq);
                let new_uri = match http::Uri::from_parts(parts) {
                    Ok(u) => u,
                    Err(e) => {
                        log::warn!("路径规范化后重组 URI 失败: {:?}", e);
                        return self.respond_invalid_uri(session, ctx).await;
                    }
                };
                session.req_header_mut().set_uri(new_uri);
            }
        }

        // 作用域内仅做唯一一次快照加载并匹配路由；命中后将代际句柄锚定到 ProxyCtx，
        // 后续 upstream_peer/LB/超时阶段直接零原子加载 O(1) 槽位索引复用，消除跨代际撕裂窗口。
        let (matched_entry, mcp_dispatch, matched_generation) = {
            let state = self.state.load_full();
            let req_header = session.req_header();
            let path = req_header.uri.path();
            let method = req_header.method.as_str();

            let match_result = state.route_registry.match_route_fast_entry(
                path,
                method,
                req_header.uri.query(),
                |name, cb| {
                    if name.eq_ignore_ascii_case("Host") {
                        // HTTP/2 客户端不发送 host 头:规范将 :authority 伪头解析进
                        // uri 的 authority,HeaderMap 中无 "Host" 键。若不兜底,
                        // 配置了 host 谓词的路由在 h2 流量下永不命中且无任何告警。
                        let mut found = false;
                        for val in req_header.headers.get_all(name) {
                            if let Ok(s) = val.to_str() {
                                found = true;
                                if !cb(s) {
                                    return;
                                }
                            }
                        }
                        if !found && let Some(h) = req_header.uri.host() {
                            cb(h);
                        }
                    } else {
                        for val in req_header.headers.get_all(name) {
                            if let Ok(s) = val.to_str()
                                && !cb(s)
                            {
                                return;
                            }
                        }
                    }
                },
            );

            if let Some(entry) = match_result {
                let mcp_hint = if matches!(entry.data.executor, crate::engine::RouteExecutor::Mcp) {
                    Some((state.mcp.clone(), state.mcp.match_endpoint(path)))
                } else {
                    None
                };
                (Some(entry.clone()), mcp_hint, Some(state))
            } else if !state.dynamic_routes.is_empty()
                && let Some(first_seg) = path.split('/').find(|s| !s.is_empty())
                && let Some(dyn_entry) = state.dynamic_routes.get(first_seg)
            {
                (Some(dyn_entry.clone()), None, Some(state))
            } else {
                match handler::match_mcp_fallback_route(&state, path) {
                    Some((entry, endpoint)) => {
                        let mcp_snapshot = state.mcp.clone();
                        (Some(entry), Some((mcp_snapshot, endpoint)), Some(state))
                    }
                    None => (None, None, None),
                }
            }
        };

        let entry = match matched_entry {
            Some(val) => val,
            None => {
                let path = session.req_header().uri.path();
                debug!("请求匹配失败 path: {}", path);
                ctx.metrics.route_match_failures.inc();
                ctx.plugin.mark_short_circuit(
                    404,
                    Some("Router"),
                    Some(Cow::Owned(format!("未匹配到任何路由规则: {}", path))),
                );
                let err_json = GatewayErrorResponse::new_json(
                    None,
                    "Not Found",
                    &format!("请求匹配失败 path: {}", path),
                );
                respond_short_circuit(session, 404, err_json, None).await?;
                record_short_circuit(ctx, session, "Router", 404);
                return Ok(true);
            }
        };
        if let Some(generation) = matched_generation {
            ctx.set_generation(generation);
        }
        if let Some((mcp_snapshot, endpoint)) = mcp_dispatch {
            ctx.set_mcp_dispatch(mcp_snapshot, endpoint);
        }
        let route = &entry.route;
        ctx.plugin.is_websocket = route.target.is_ws();
        if !entry.data.plugins.all.is_empty() {
            ctx.plugin.route_id = Some(Arc::clone(&entry.route.id));
            ctx.plugin.plugin_names_header = Some(entry.data.plugins.plugin_names_header.clone());
        }

        debug!(
            "请求已成功匹配到路由 [{}] (目标 URI: {})",
            route.id, route.uri
        );

        // 仅当路由声明了 strip_prefix/strip_index 时才扫描路径做改写；
        // 且仅当流水线确实包含依赖 original_path 的插件（如 ApiSignature）时才快照原始路径，避免无谓堆分配。
        if route.strip_prefix.is_some() || route.strip_index.is_some() {
            let need_original_path = entry.data.plugins.needs_original_path;
            let raw_path = session.req_header().uri.path();
            if need_original_path {
                ctx.plugin.original_path = Some(raw_path.to_string());
            }
            if let Some(new_path) = rewrite_path(raw_path, route.strip_prefix, route.strip_index) {
                let new_path = new_path.into_owned();
                let mut parts = session.req_header().uri.clone().into_parts();
                let pq: http::uri::PathAndQuery =
                    if let Some(query) = parts.path_and_query.as_ref().and_then(|pq| pq.query()) {
                        let mut pq_buf = String::with_capacity(new_path.len() + 1 + query.len());
                        pq_buf.push_str(&new_path);
                        pq_buf.push('?');
                        pq_buf.push_str(query);
                        pq_buf.parse()
                    } else {
                        new_path.parse()
                    }
                    .map_err(|e| {
                        error!("解析内置改写后的 PathAndQuery 失败: {:?}", e);
                        pingora::Error::new_str("UriParseError")
                    })?;
                parts.path_and_query = Some(pq);
                let new_uri = http::Uri::from_parts(parts).map_err(|e| {
                    error!("重组内置改写后的 URI 失败: {:?}", e);
                    pingora::Error::new_str("UriParseError")
                })?;
                session.req_header_mut().set_uri(new_uri);
                debug!(
                    "路由 [{}] 内置改写请求 URI 路径成功，当前路径为: {}",
                    route.id,
                    session.req_header().uri.path()
                );
            }
        }

        ctx.plugin.upstream_uri = if tracing::enabled!(target: "access", tracing::Level::INFO) {
            Some(session.req_header().uri.to_string())
        } else {
            None
        };

        ctx.matched_entry = Some(entry);
        if self.run_request_plugins(session, ctx).await? {
            return Ok(true);
        }

        ctx.route_executor()
            .post_request_filter(self, session, ctx)
            .await
    }

    /// 统一返回 URI 规范化失败的 400 短路响应并同步短路上下文状态。
    async fn respond_invalid_uri(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        let err =
            GatewayErrorResponse::new_json(None, "Bad Request", "请求 URI 路径非法或无法规范化");
        ctx.plugin.mark_short_circuit(
            400,
            Some("Router"),
            Some(Cow::Borrowed("请求 URI 路径非法或无法规范化")),
        );
        respond_short_circuit(session, 400, err, None).await?;
        record_short_circuit(ctx, session, "Router", 400);
        Ok(true)
    }

    pub(crate) async fn run_request_plugins(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        let outcome = {
            let Some(matched) = ctx.matched_entry.as_ref() else {
                return Ok(false);
            };
            run_request_filters(session, &matched.data.plugins, &mut ctx.plugin).await
        };

        match outcome {
            RequestPluginOutcome::Continue => Ok(false),
            RequestPluginOutcome::ShortCircuit(short_circuit) => {
                self.respond_request_plugin_short_circuit(session, ctx, short_circuit)
                    .await
            }
            RequestPluginOutcome::Failed { index, error } => {
                self.respond_request_plugin_failure(session, ctx, index, &error)
                    .await
            }
        }
    }

    /// 写回前置插件短路响应并记录对应指标。
    async fn respond_request_plugin_short_circuit(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        short_circuit: super::plugin_runner::RequestPluginShortCircuit,
    ) -> pingora::Result<bool> {
        let plugin = ctx
            .matched_entry
            .as_ref()
            .map(|matched| {
                matched.data.plugins.request_filters[short_circuit.index]
                    .plugin
                    .clone()
            })
            .ok_or_else(|| pingora::Error::new_str(super::proxy_err::ROUTE_MISSING))?;
        if log::log_enabled!(log::Level::Debug) {
            let client_ip = ctx.plugin.client_ip_str().into_owned();
            let uri = session.req_header().uri.to_string();
            let method = session.req_header().method.as_str();
            let reason = short_circuit.reason.as_deref().unwrap_or("已触发短路拦截");
            let request_id = ctx.plugin.ensure_request_id().to_string();
            log::debug!(
                "[{}] 前置插件 [{}] 拦截请求 [{} {}] | 命中路由:[{}] | 客户端IP:{} | 状态码:{} | 拦截原因: {}",
                request_id,
                plugin.name(),
                method,
                uri,
                ctx.route_id(),
                client_ip,
                short_circuit.status,
                reason
            );
        }
        ctx.plugin.mark_short_circuit(
            short_circuit.status,
            Some(plugin.name()),
            short_circuit.reason,
        );
        let headers = ctx
            .route_executor()
            .decorate_short_circuit_headers(short_circuit.headers);
        respond_short_circuit(
            session,
            short_circuit.status,
            short_circuit.body,
            headers.as_deref(),
        )
        .await?;
        record_plugin_short_circuit(ctx, session, plugin.as_ref(), short_circuit.status);
        Ok(true)
    }

    /// 写回前置插件 Fail-Closed 错误响应。
    async fn respond_request_plugin_failure(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        index: usize,
        error: &anyhow::Error,
    ) -> pingora::Result<bool> {
        let plugin = ctx
            .matched_entry
            .as_ref()
            .map(|matched| matched.data.plugins.request_filters[index].plugin.clone())
            .ok_or_else(|| pingora::Error::new_str(super::proxy_err::ROUTE_MISSING))?;
        let request_id = ctx.plugin.ensure_request_id().to_string();
        error!(
            "[{}] 前置插件 [{}] 执行异常: {:?}",
            request_id,
            plugin.name(),
            error
        );
        ctx.plugin.mark_short_circuit(
            500,
            Some(plugin.name()),
            Some(Cow::Owned(format!("插件执行异常: {error:?}"))),
        );
        let error_body =
            GatewayErrorResponse::new_json(None, "Internal Server Error", "网关内部插件执行失败");
        let headers = ctx.route_executor().decorate_short_circuit_headers(None);
        respond_short_circuit(session, 500, error_body, headers.as_deref()).await?;
        record_short_circuit(ctx, session, plugin.name(), 500);
        Ok(true)
    }

    pub(crate) async fn handle_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        ctx.plugin.upstream_status = Some(upstream_response.status.as_u16());
        ctx.route_executor()
            .response_filter(session, upstream_response, ctx)
            .await
    }

    pub(crate) async fn handle_request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        ctx.route_executor()
            .request_body_filter(session, body, end_of_stream, ctx)
            .await?;
        if end_of_stream {
            ctx.plugin.upstream_start = Some(Instant::now());
        }
        Ok(())
    }

    pub(crate) async fn handle_upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        ctx.plugin.upstream_start.get_or_insert_with(Instant::now);
        ctx.route_executor()
            .upstream_request_filter(session, upstream_request, ctx)
            .await
    }

    pub(crate) fn handle_response_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Option<std::time::Duration>> {
        ctx.route_executor()
            .response_body_filter(self, session, body, end_of_stream, ctx)
    }
}
