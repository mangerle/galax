//! Pingora 数据面请求/响应过滤生命周期驱动。
//!
//! 负责请求入口埋点、路径规范化安全检查、单次代际快照路由匹配、内置 URI 前缀改写
//! 以及插件链与下游/上游流式钩子编排；短路写回与指标记账已拆分至 [`super::short_circuit`]。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use log::{debug, error};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;

use galax_model::url_util::{contains_encoded_path_traversal, is_clean_path, normalize_path};
use galax_plugin::PluginCtx;
use galax_plugin::headers::{X_FORWARDED_FOR, X_REQUEST_ID, X_TRACE_ID};
use galax_router::{HeaderLookup, Route, RouteEntry};
use http::header::{HOST, HeaderName};
use std::borrow::Cow;

use super::path::{rebuild_uri_with_path, rewrite_path};
use super::plugin_runner::{RequestPluginOutcome, run_request_filters};
use crate::ProxyCtx;
use crate::engine::{CompiledRoute, CompiledTarget, LifecycleState, ProxyEngine, RouteExecutor};
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::grpc_transcode::GrpcTranscodeHandler;
use crate::tracing_ctx::{TRACEPARENT_HEADER, TRACESTATE_HEADER, TraceContext};

/// 基于 Pingora [`RequestHeader`] 的只读路由头查询视图，
/// 对 HTTP/2 缺失 `Host` 头时自动回退读取 `:authority` 伪头主机名（零堆分配）。
struct RouteHeaderLookup<'a>(&'a RequestHeader);

impl HeaderLookup for RouteHeaderLookup<'_> {
    #[inline]
    fn for_each_header(&self, name: &HeaderName, visit: &mut dyn FnMut(&str) -> bool) {
        if name == HOST {
            let mut found = false;
            for val in self.0.headers.get_all(HOST) {
                if let Ok(s) = val.to_str() {
                    found = true;
                    if !visit(s) {
                        return;
                    }
                }
            }
            if !found && let Some(h) = self.0.uri.host() {
                let _ = visit(h);
            }
        } else {
            for val in self.0.headers.get_all(name) {
                if let Ok(s) = val.to_str()
                    && !visit(s)
                {
                    return;
                }
            }
        }
    }

    #[inline]
    fn first_header(&self, name: &HeaderName) -> Option<&str> {
        if let Some(val) = self.0.headers.get(name).and_then(|v| v.to_str().ok()) {
            return Some(val);
        }
        if name == HOST {
            return self.0.uri.host();
        }
        None
    }
}

impl ProxyEngine {
    /// 请求最早期埋点：记录到达时刻、在途计数、链路请求 ID 与客户端 IP。
    pub(crate) fn handle_early_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        ctx.mark_request_start(Instant::now());
        self.resources.metrics.active_requests.inc();
        if self.resources.tap.has_subscribers() {
            ctx.enable_tap_profiler();
        }

        // 1. 仅当请求头已携带跟踪 ID 时记录，否则延后至实际消费（日志/错误追踪）时惰性生成
        if let Some(req_id) = session
            .req_header()
            .headers
            .get(&X_REQUEST_ID)
            .or_else(|| session.req_header().headers.get(&X_TRACE_ID))
            .and_then(|v| v.to_str().ok())
        {
            ctx.set_request_id(req_id.to_string());
        }

        // 2. 提取客户端真实 IP 地址（优先使用栈上 IpAddr，零堆分配，并缓存直连对端 IP 供插件复用）
        if let Some(ip) = session
            .client_addr()
            .and_then(|addr| addr.as_inet())
            .map(|inet| inet.ip())
        {
            ctx.set_direct_client_ip(ip);
        } else if let Some(raw_ip) = session
            .req_header()
            .headers
            .get(&X_FORWARDED_FOR)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Ok(ip) = raw_ip.parse::<std::net::IpAddr>() {
                ctx.set_client_ip_addr(ip);
            } else {
                ctx.set_client_ip_raw(raw_ip.to_string());
            }
        }

        // 3. 启用分布式链路追踪时，按 W3C Trace Context 规范提取或生成 traceparent 上下文
        if self.tracing.is_enabled() {
            let headers = &session.req_header().headers;
            let traceparent = headers
                .get(TRACEPARENT_HEADER)
                .and_then(|v| v.to_str().ok());
            let tracestate = headers.get(TRACESTATE_HEADER).and_then(|v| v.to_str().ok());
            ctx.set_trace_ctx(TraceContext::extract_or_start(
                traceparent,
                tracestate,
                self.tracing.sample_ratio(),
            ));
        }

        // 认证凭据标记由实际执行认证的插件写入；响应缓存仍自行检查原始 Authorization/Cookie
        // 头，因此此处不再重复探测认证头，避免与 Jwt/BasicAuth 等插件重复 HeaderMap::find。
        Ok(())
    }

    /// 核心请求过滤主流程：门禁检查 -> 路径安全规范化 -> 单快照匹配 -> 内置改写 -> 插件与协议分发。
    pub(crate) async fn handle_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        if self.check_lifecycle_available(session, ctx).await? {
            return Ok(true);
        }
        if self.normalize_and_guard_request_uri(session, ctx).await? {
            return Ok(true);
        }
        if self.reject_ambiguous_host_header(session, ctx).await? {
            return Ok(true);
        }
        let acme = self.acme_challenges.load();
        if !acme.is_empty()
            && self
                .try_handle_acme_http01_challenge(session, ctx, &acme)
                .await?
        {
            return Ok(true);
        }
        let state = self.state.load();
        let match_t0 = ctx.tap_start_route_match();
        let Some(entry) = self.match_route_and_anchor_generation(session, ctx, &state) else {
            return self.respond_route_not_found(session, ctx).await;
        };
        ctx.tap_finish_route_match(match_t0);

        let route = &entry.route;
        debug!(
            "请求已成功匹配到路由 [{}] (目标 URI: {})",
            route.id, route.uri
        );

        // 静态路由的 alias 裁剪与 strip_prefix/strip_index 仅影响磁盘文件路径映射，
        // 留在静态执行器内部零拷贝处理，不篡改 Session URI，保证插件与访问日志读取真实客户端路径。
        let executor = entry.payload.executor();
        if !matches!(executor, RouteExecutor::Static)
            && (route.strip_prefix.is_some() || route.strip_index.is_some())
        {
            Self::apply_route_path_rewrite(
                session,
                ctx,
                route,
                entry.payload.plugins.needs_original_path(),
            )?;
        }

        ctx.begin_executor(executor);
        ctx.matched_entry = Some(entry);
        if self.run_request_plugins(session, ctx).await? {
            return Ok(true);
        }
        ctx.tap_mark_upstream_connect_start();

        ctx.route_executor()
            .post_request_filter(self, session, ctx)
            .await
    }

    /// 拦截并直接短路响应 ACME HTTP-01 挑战请求（`GET /.well-known/acme-challenge/{token}`）。
    ///
    /// 调用方已通过独立 `acme_challenges` 表完成 O(1) 空表快逃逸，
    /// 正常无续签窗口期完全不执行路径前缀匹配，且不触碰 L7 路由代际。
    async fn try_handle_acme_http01_challenge(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        challenges: &HashMap<String, String>,
    ) -> pingora::Result<bool> {
        const ACME_PREFIX: &str = "/.well-known/acme-challenge/";
        let req = session.req_header();
        if req.method != http::Method::GET {
            return Ok(false);
        }
        let Some(token) = req.uri.path().strip_prefix(ACME_PREFIX) else {
            return Ok(false);
        };
        if token.is_empty() || token.contains('/') {
            return Ok(false);
        }

        let Some(key_auth) = challenges.get(token) else {
            return Ok(false);
        };

        let acme_headers = [(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain; charset=utf-8"),
        )];
        respond_short_circuit(
            session,
            200,
            bytes::Bytes::copy_from_slice(key_auth.as_bytes()),
            Some(&acme_headers),
        )
        .await?;
        ctx.mark_short_circuit(
            200,
            "acme_http01",
            Some(Cow::Borrowed("ACME HTTP-01 挑战响应")),
        );
        super::short_circuit::record_short_circuit(
            &self.resources.metrics,
            ctx,
            session,
            "acme_http01",
            200,
        );
        Ok(true)
    }

    /// 拒绝携带多个 Host 头的请求，避免 Host 谓词 OR 匹配语义被歧义 Host 绕过。
    async fn reject_ambiguous_host_header(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        if session
            .req_header()
            .headers
            .get_all(http::header::HOST)
            .iter()
            .count()
            <= 1
        {
            return Ok(false);
        }
        error!("请求包含多个 Host 请求头，已按非法请求拒绝");
        ctx.mark_short_circuit(
            400,
            "Router",
            Some(Cow::Borrowed("请求包含多个 Host 请求头")),
        );
        let body = GatewayErrorResponse::new_json(None, "Bad Request", "请求包含多个 Host 请求头");
        respond_short_circuit(session, 400, body, None).await?;
        super::short_circuit::record_short_circuit(
            &self.resources.metrics,
            ctx,
            session,
            "Router",
            400,
        );
        Ok(true)
    }

    /// 校验网关生命周期状态；未就绪或停机时直接拒绝请求。
    async fn check_lifecycle_available(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        let unavailable = match self.lifecycle_state() {
            LifecycleState::Ready => return Ok(false),
            LifecycleState::Starting => (
                "网关尚未就绪",
                "网关控制面尚未完成配置提交，当前拒绝数据面流量",
            ),
            LifecycleState::Draining => {
                ("网关正在停机", "网关正在优雅停机，当前拒绝新的数据面请求")
            }
            LifecycleState::Failed => (
                "网关控制面故障",
                "网关控制面处于故障状态，当前拒绝数据面流量",
            ),
        };
        self.respond_lifecycle_unavailable(session, ctx, unavailable.0, unavailable.1)
            .await
    }

    /// 执行 RFC 3986 路径规范化与编码穿越拦截（干净路径通过单次字节扫描零分配放行）。
    async fn normalize_and_guard_request_uri(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        let raw_path = session.req_header().uri.path();
        if raw_path.contains('\\') {
            log::warn!("请求路径包含字面反斜杠，已按非法 URI 拒绝: {}", raw_path);
            return self.respond_invalid_uri(session, ctx).await;
        }
        if is_clean_path(raw_path) {
            return Ok(false);
        }
        let normalized = normalize_path(raw_path);
        if contains_encoded_path_traversal(normalized.as_ref()) {
            log::warn!(
                "请求路径包含编码路径穿越或编码分隔符，已按安全策略拒绝: {}",
                raw_path
            );
            return self.respond_invalid_uri(session, ctx).await;
        }
        if normalized.as_ref() != raw_path {
            let new_uri = match rebuild_uri_with_path(&session.req_header().uri, &normalized) {
                Ok(u) => u,
                Err(e) => {
                    log::warn!("路径规范化后重组 URI 失败: {:?}", e);
                    return self.respond_invalid_uri(session, ctx).await;
                }
            };
            session.req_header_mut().set_uri(new_uri);
        }
        Ok(false)
    }

    /// 基于已加载的唯一代际快照按“静态路由树 -> 动态发现路由 -> MCP 兜底”顺序匹配；命中后将快照锚定到上下文。
    fn match_route_and_anchor_generation(
        &self,
        session: &Session,
        ctx: &mut ProxyCtx,
        state: &Arc<crate::engine::GatewayGeneration>,
    ) -> Option<Arc<RouteEntry<CompiledRoute>>> {
        let req_header = session.req_header();
        let path = req_header.uri.path();
        let method = req_header.method.as_str();

        let headers = RouteHeaderLookup(req_header);
        let (entry, mcp_dispatch, grpc_dispatch) = if let Some(entry) = state
            .route_registry()
            .match_route_fast_entry(path, method, req_header.uri.query(), &headers)
        {
            let (mcp_hint, grpc_hint) = match &entry.payload.target {
                CompiledTarget::Mcp => (
                    Some((state.mcp().clone(), state.mcp().match_endpoint(path))),
                    None,
                ),
                CompiledTarget::GrpcTranscode { binding, .. } => {
                    let grpc_ctx = GrpcTranscodeHandler::from_compiled_binding(
                        binding,
                        req_header,
                        self.resources.body_budget.clone(),
                    )?;
                    (None, Some(grpc_ctx))
                }
                CompiledTarget::Http(_) | CompiledTarget::Static(_) => (None, None),
            };
            (entry.clone(), mcp_hint, grpc_hint)
        } else if !state.dynamic_routes().is_empty()
            && let Some(first_seg) = path.split('/').find(|s| !s.is_empty())
            && let Some(dyn_entry) = state.dynamic_routes().get(first_seg)
        {
            (dyn_entry.clone(), None, None)
        } else {
            let (entry, endpoint) = crate::mcp::match_fallback_route(state, path)?;
            (entry, Some((state.mcp().clone(), endpoint)), None)
        };

        // 仅在后续钩子需要按槽位读取同代际服务策略/路由超时或解析静态站点表时才锚定
        // `GatewayGeneration`，免去直连无槽位路由每请求对全局代际 Arc 的原子引用计数争抢。
        if entry.payload.needs_generation_anchor() {
            ctx.set_generation(Arc::clone(state));
        }
        if let Some((mcp_snapshot, endpoint)) = mcp_dispatch {
            ctx.set_mcp_dispatch(mcp_snapshot, endpoint);
        }
        if let Some(grpc_ctx) = grpc_dispatch {
            ctx.set_grpc_transcode(grpc_ctx);
        }
        Some(entry)
    }

    /// 应用路由内置 `strip_prefix` / `strip_index` 路径改写（仅用于网络上游/MCP 路由）。
    ///
    /// 发生改写时按需保留原始路径供插件读取，并写回请求 URI。
    fn apply_route_path_rewrite(
        session: &mut Session,
        ctx: &mut ProxyCtx,
        route: &Route,
        needs_original_path: bool,
    ) -> pingora::Result<()> {
        let raw_path = session.req_header().uri.path();
        if needs_original_path {
            ctx.set_original_path(raw_path.to_string());
        }
        let Some(new_path) = rewrite_path(raw_path, route.strip_prefix, route.strip_index) else {
            return Ok(());
        };
        let new_uri =
            rebuild_uri_with_path(&session.req_header().uri, new_path.as_ref()).map_err(|e| {
                error!("重组内置改写后的 URI 失败: {:?}", e);
                pingora::Error::new_str("UriParseError")
            })?;
        session.req_header_mut().set_uri(new_uri);
        debug!(
            "路由 [{}] 内置改写请求 URI 路径成功，当前路径为: {}",
            route.id,
            session.req_header().uri.path()
        );
        Ok(())
    }

    /// 驱动前置请求插件流水线。
    pub(crate) async fn run_request_plugins(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
        let mut tap_timings = ctx.tap_profiler_mut().map(|_| Vec::new());
        let outcome = {
            let ProxyCtx {
                core,
                plugin: plugin_state,
                matched_entry,
                cold,
                ..
            } = ctx;
            let Some(matched) = matched_entry.as_ref() else {
                return Ok(false);
            };
            let mut plugin_ctx = PluginCtx::new(
                ProxyCtx::build_view(core, Some(matched), cold.as_deref()),
                plugin_state,
            );
            run_request_filters(
                session,
                &matched.payload.plugins,
                &mut plugin_ctx,
                tap_timings.as_mut(),
            )
            .await
        };
        if let (Some(timings), Some(profiler)) = (tap_timings, ctx.tap_profiler_mut()) {
            profiler.plugins.extend(timings);
        }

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

    pub(crate) fn handle_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        ctx.set_upstream_status(upstream_response.status.as_u16());
        ctx.route_executor()
            .response_filter(self, session, upstream_response, ctx)
    }

    pub(crate) async fn handle_request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        ctx.route_executor()
            .request_body_filter(self, session, body, end_of_stream, ctx)
            .await?;
        if end_of_stream {
            ctx.mark_upstream_start(Instant::now());
        }
        Ok(())
    }

    pub(crate) fn handle_upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        if ctx.upstream_start().is_none() {
            ctx.mark_upstream_start(Instant::now());
        }
        ctx.route_executor()
            .upstream_request_filter(session, upstream_request, ctx)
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
