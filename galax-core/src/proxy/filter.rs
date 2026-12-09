use std::time::Instant;

use log::{debug, error};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;

use crate::ProxyCtx;
use galax_plugin::{GatewayPlugin, HookOutput, PluginAction, PluginPhase};

use super::handler;
use super::metrics_labels::{metric_status_label, record_request};
use super::path::rewrite_path;
use crate::engine::{LifecycleState, ProxyEngine};
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::metrics;

/// 统一记录一次成功写出的网关短路响应。
///
/// 指标必须由所有短路入口共用，避免插件、路由、生命周期等路径各自决定是否记账，
/// 导致部分请求在监控中完全不可见。
pub(crate) fn record_short_circuit(ctx: &ProxyCtx, session: &Session, source: &str, status: u16) {
    let route_id = ctx.route_id();
    let method = session.req_header().method.as_str();
    let status_str = metric_status_label(status);
    metrics::PLUGIN_SHORT_CIRCUITS
        .with_label_values(&[route_id, source, status_str])
        .inc();
    record_request(route_id, method, status);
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
        metrics::ACTIVE_REQUESTS.inc();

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
            ctx.plugin
                .mark_short_circuit(503, Some("ControlPlane"), Some(reason.to_string()));
            respond_short_circuit(session, 503, &body, None).await?;
            record_short_circuit(ctx, session, "ControlPlane", 503);
            return Ok(true);
        }

        // 路径规范化防护 (SEC-1):
        // 遵循 RFC 3986 消除点段（/../、/./）与多重斜杠，防止路径遍历绕过路由匹配与鉴权插件。
        let raw_path = session.req_header().uri.path();
        let normalized = galax_common::url_util::normalize_path(raw_path);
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

        // 作用域内快照加载并匹配路由（单次查表直接拿到 Route + CompiledPluginPipeline + PrecomputedPeerPolicy）
        let matched_entry = {
            let state = self.state.load();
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
                Some(entry.clone())
            } else if !state.dynamic_routes.is_empty()
                && let Some(first_seg) = path.split('/').find(|s| !s.is_empty())
                && let Some(dyn_entry) = state.dynamic_routes.get(first_seg)
            {
                Some(dyn_entry.clone())
            } else {
                handler::match_mcp_fallback_route(&state, path)
            }
        };

        let entry = match matched_entry {
            Some(val) => val,
            None => {
                let path = session.req_header().uri.path();
                debug!("请求匹配失败 path: {}", path);
                metrics::ROUTE_MATCH_FAILURES.inc();
                ctx.plugin.mark_short_circuit(
                    404,
                    Some("Router"),
                    Some(format!("未匹配到任何路由规则: {}", path)),
                );
                let err_json = GatewayErrorResponse::new_json(
                    None,
                    "Not Found",
                    &format!("请求匹配失败 path: {}", path),
                );
                respond_short_circuit(session, 404, &err_json, None).await?;
                record_short_circuit(ctx, session, "Router", 404);
                return Ok(true);
            }
        };
        let route = &entry.route;
        ctx.plugin.route_id = Some(entry.data.route_label.clone());
        ctx.plugin.is_websocket = route.target.is_ws();
        ctx.plugin.plugin_names_header = Some(entry.data.plugins.plugin_names_header.clone());

        debug!(
            "请求已成功匹配到路由 [{}] (目标 URI: {})",
            route.id, route.uri
        );

        // 仅当路由声明了 strip_prefix/strip_index 时才克隆 URI 做改写;
        // 未声明的纯转发路由(绝大多数)零克隆。
        if route.strip_prefix.is_some() || route.strip_index.is_some() {
            // 改写前快照原始路径:签名类插件须基于客户端实际发送的路径验签,
            // 否则 strip 路由上签名必验失败(见 ProxyCtx::original_path)。
            ctx.plugin.original_path = Some(session.req_header().uri.path().to_string());
            let uri = session.req_header().uri.clone();
            if let Some(new_path) = rewrite_path(uri.path(), route.strip_prefix, route.strip_index)
            {
                let mut parts = uri.into_parts();
                let new_pq_str =
                    if let Some(query) = parts.path_and_query.as_ref().and_then(|pq| pq.query()) {
                        format!("{}?{}", new_path, query)
                    } else {
                        new_path
                    };
                let pq: http::uri::PathAndQuery = new_pq_str.parse().map_err(|e| {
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

        handler::select_handler(ctx)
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
            Some("请求 URI 路径非法或无法规范化".to_string()),
        );
        respond_short_circuit(session, 400, &err, None).await?;
        record_short_circuit(ctx, session, "Router", 400);
        Ok(true)
    }

    pub(crate) async fn run_request_plugins(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        enum HookAbort {
            ShortCircuit {
                idx: usize,
                status: u16,
                body: bytes::Bytes,
                headers: Option<Vec<(String, String)>>,
                reason: Option<String>,
            },
            Error {
                idx: usize,
                err: anyhow::Error,
            },
        }

        let abort = if let Some(ref matched) = ctx.matched_entry {
            let mut found = None;
            for (idx, entry) in matched.data.plugins.request_filters.iter().enumerate() {
                let plugin = &entry.plugin;
                ctx.plugin.set_active_slot(entry.slot);
                let action = match plugin.request_filter(session, &mut ctx.plugin) {
                    HookOutput::Ready(res) => res,
                    HookOutput::Pending(fut) => fut.await,
                };
                match action {
                    Ok(PluginAction::Continue) => {}
                    Ok(PluginAction::ShortCircuit {
                        status,
                        body,
                        headers,
                        reason,
                    }) => {
                        found = Some(HookAbort::ShortCircuit {
                            idx,
                            status,
                            body,
                            headers,
                            reason,
                        });
                        break;
                    }
                    Err(err) => {
                        if plugin.error_policy(PluginPhase::Request).should_abort() {
                            found = Some(HookAbort::Error {
                                idx,
                                err: anyhow::Error::from(err),
                            });
                            break;
                        }
                        log::warn!(
                            "插件 [{}] 请求过滤失败，按 Fail-Open 策略跳过: {:?}",
                            plugin.name(),
                            err
                        );
                    }
                }
            }
            found
        } else {
            return Ok(false);
        };

        let Some(abort) = abort else {
            return Ok(false);
        };
        match abort {
            HookAbort::ShortCircuit {
                idx,
                status,
                body,
                headers,
                reason,
            } => {
                let plugin = ctx
                    .matched_entry
                    .as_ref()
                    .map(|m| m.data.plugins.request_filters[idx].plugin.clone())
                    .ok_or_else(|| pingora::Error::new_str(super::proxy_err::ROUTE_MISSING))?;
                let client_ip = ctx.plugin.client_ip_str().into_owned();
                let uri_str = session.req_header().uri.to_string();
                let method = session.req_header().method.as_str();
                let reason_str = reason.as_deref().unwrap_or("已触发短路拦截");
                let req_id = ctx.plugin.ensure_request_id().to_string();
                log::debug!(
                    "[{}] 前置插件 [{}] 拦截请求 [{} {}] | 命中路由:[{}] | 客户端IP:{} | 状态码:{} | 拦截原因: {}",
                    req_id,
                    plugin.name(),
                    method,
                    uri_str,
                    ctx.route_id(),
                    client_ip,
                    status,
                    reason_str
                );
                ctx.plugin
                    .mark_short_circuit(status, Some(plugin.name()), reason);
                record_plugin_short_circuit(ctx, session, plugin.as_ref(), status);
                let headers = handler::select_handler(ctx).decorate_short_circuit_headers(headers);
                respond_short_circuit(session, status, &body, headers).await?;
                Ok(true)
            }
            HookAbort::Error { idx, err } => {
                let plugin = ctx
                    .matched_entry
                    .as_ref()
                    .map(|m| m.data.plugins.request_filters[idx].plugin.clone())
                    .ok_or_else(|| pingora::Error::new_str(super::proxy_err::ROUTE_MISSING))?;
                let req_id = ctx.plugin.ensure_request_id().to_string();
                error!(
                    "[{}] 前置插件 [{}] 执行异常: {:?}",
                    req_id,
                    plugin.name(),
                    err
                );
                ctx.plugin.mark_short_circuit(
                    500,
                    Some(plugin.name()),
                    Some(format!("插件执行异常: {:?}", err)),
                );
                let err_json = GatewayErrorResponse::new_json(
                    None,
                    "Internal Server Error",
                    "网关内部插件执行失败",
                );
                let headers = handler::select_handler(ctx).decorate_short_circuit_headers(None);
                respond_short_circuit(session, 500, &err_json, headers).await?;
                record_short_circuit(ctx, session, plugin.name(), 500);
                Ok(true)
            }
        }
    }

    pub(crate) async fn handle_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        ctx.plugin.upstream_status = Some(upstream_response.status.as_u16());
        handler::select_handler(ctx)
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
        handler::select_handler(ctx)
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
        handler::select_handler(ctx)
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
        handler::select_handler(ctx).response_body_filter(self, session, body, end_of_stream, ctx)
    }
}
