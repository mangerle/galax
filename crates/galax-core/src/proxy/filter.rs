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
use openssl::ssl::NameType;
use std::borrow::Cow;

use super::RequestState;
use super::path::{rebuild_uri_with_path, rewrite_path};
use super::plugin_runner::{RequestPluginOutcome, run_request_filters};
use crate::ProxyCtx;
use crate::engine::{CompiledRoute, CompiledTarget, LifecycleState, ProxyEngine};
use crate::error::{GatewayErrorResponse, respond_short_circuit};
use crate::tls::{MTLS_HEADERS, extract_client_cert_info, has_client_cert_or_error};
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
            ctx.set_request_id(req_id);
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
        // 仅在下游确实建立了 TLS 会话时校验 SNI/Host 一致性、提取客户端证书并按策略防伪造剥离/注入头。
        if self
            .apply_downstream_mtls_identity(session, ctx, &state)
            .await?
        {
            return Ok(true);
        }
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

        // 声明保留原始 Session URI 的本地处理器（如静态站点）在内部零拷贝裁剪路径，
        // 不篡改 Session URI，保证插件与访问日志读取真实客户端路径。
        if !entry.payload.target.preserves_session_uri()
            && (route.strip_prefix.is_some() || route.strip_index.is_some())
        {
            Self::apply_route_path_rewrite(
                session,
                ctx,
                route,
                entry.payload.plugins.needs_original_path(),
            )?;
        }

        ctx.begin_proxying();
        if let Some(handler) = entry.payload.target.local_handler() {
            handler.on_route_matched(ctx);
        }
        ctx.matched_entry = Some(entry);
        if self.run_request_plugins(session, ctx).await? {
            return Ok(true);
        }
        ctx.tap_mark_upstream_connect_start();

        self.dispatch_post_request_filter(session, ctx).await
    }

    /// 提取下游 TLS 客户端证书信息写入 `ColdCtx`，并按 SNI/Host 双边策略防伪造剥离与注入 `X-SSL-Client-*`。
    ///
    /// # 安全边界（Why）
    /// - 若客户端使用普通域名 SNI 建连却发送 mTLS 域名的 HTTP `Host`（域前置攻击），
    ///   二者 mTLS 策略域不一致时直接返回 `421 Misdirected Request`，杜绝绕过头剥离或错误身份注入；
    /// - 剥离伪造头与采信客户端证书分离判定，确保不会遗漏伪造头透传至上游。
    async fn apply_downstream_mtls_identity(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        state: &crate::engine::GatewayGeneration,
    ) -> pingora::Result<bool> {
        let Some(ssl) = session.stream().and_then(|stream| stream.get_ssl()) else {
            return Ok(false);
        };
        let tls_mgr = state.tls_cert_manager();
        let sni_host = ssl.servername(NameType::HOST_NAME);
        let http_host = session
            .req_header()
            .headers
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .or_else(|| session.req_header().uri.host())
            .unwrap_or("");
        let host_forward = tls_mgr.should_forward_client_cert_headers(http_host);
        let sni_forward = sni_host.map(|h| tls_mgr.should_forward_client_cert_headers(h));

        if let Some(sf) = sni_forward
            && sf != host_forward
        {
            let msg = "SNI 与 Host 所属 mTLS 安全策略不一致，拒绝域前置请求";
            respond_short_circuit(
                session,
                421,
                bytes::Bytes::from_static(msg.as_bytes()),
                None,
            )
            .await?;
            ctx.mark_short_circuit(421, "mtls_sni_mismatch", Some(Cow::Borrowed(msg)));
            super::short_circuit::record_short_circuit(
                &self.resources.metrics,
                ctx,
                session,
                "mtls_sni_mismatch",
                421,
            );
            return Ok(true);
        }

        let should_forward = sni_forward.unwrap_or(host_forward);
        // 普通单向 HTTPS 请求（未开启透传且无对端证书）直接短路，避免每请求重复解析 X.509。
        let cert_info = if should_forward || has_client_cert_or_error(ssl) {
            extract_client_cert_info(ssl)
        } else {
            None
        };

        if should_forward {
            let req = session.req_header_mut();
            for name in MTLS_HEADERS {
                while req.remove_header(name).is_some() {}
            }
            if let Some(ref info) = cert_info {
                let pairs = [
                    ("x-ssl-client-verify", info.verify.as_str()),
                    ("x-ssl-client-dn", info.subject_dn.as_str()),
                    ("x-ssl-client-issuer", info.issuer_dn.as_str()),
                    ("x-ssl-client-serial", info.serial.as_str()),
                    ("x-ssl-client-fingerprint", info.fingerprint_sha256.as_str()),
                    ("x-ssl-client-san", info.san.as_str()),
                ];
                for (name, val) in pairs {
                    if !val.is_empty()
                        && let Ok(hv) = http::HeaderValue::from_str(val)
                    {
                        let _ = req.insert_header(name, hv);
                    }
                }
            } else {
                let _ = req.insert_header(
                    "x-ssl-client-verify",
                    http::HeaderValue::from_static("NONE"),
                );
            }
        }

        if let Some(info) = cert_info {
            ctx.cold.get_or_insert_with(Default::default).client_cert = Some(info);
        }
        Ok(false)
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
        let (entry, stream_codec) = if let Some(entry) = state
            .route_registry()
            .match_route_fast_entry(path, method, req_header.uri.query(), &headers)
        {
            let codec = match &entry.payload.target {
                CompiledTarget::Proxy {
                    codec: Some(factory),
                    ..
                } => Some(factory.start_session(req_header, self.resources.body_budget.clone())?),
                _ => None,
            };
            (entry.clone(), codec)
        } else if !state.dynamic_routes().is_empty()
            && let Some(first_seg) = path.split('/').find(|s| !s.is_empty())
            && let Some(dyn_entry) = state.dynamic_routes().get(first_seg)
        {
            (dyn_entry.clone(), None)
        } else {
            let entry = state.match_fallback_route(path)?;
            (entry, None)
        };

        // 仅在后续钩子需要按槽位读取同代际服务策略/路由超时或本地处理器声明需要代际视图时才锚定
        // `GatewayGeneration`，免去直连无槽位路由每请求对全局代际 Arc 的原子引用计数争抢。
        if entry.payload.needs_generation_anchor() {
            ctx.set_generation(Arc::clone(state));
        }
        if let Some(codec) = stream_codec {
            ctx.set_stream_codec(codec);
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
            let RequestState {
                core,
                plugin: plugin_state,
                matched_entry,
                cold,
                ..
            } = &mut ctx.state;
            let Some(matched) = matched_entry.as_ref() else {
                return Ok(false);
            };
            let mut plugin_ctx = PluginCtx::new(
                RequestState::build_view(core, Some(matched), cold.as_deref()),
                plugin_state,
            );
            run_request_filters(
                session,
                &matched.payload.plugins,
                &mut plugin_ctx,
                &self.resources.metrics,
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
        self.dispatch_response_filter(session, upstream_response, ctx)
    }

    pub(crate) async fn handle_request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        self.dispatch_request_body_filter(session, body, end_of_stream, ctx)
            .await?;
        if end_of_stream {
            ctx.mark_upstream_start(Instant::now());
        }
        Ok(())
    }

    pub(crate) fn handle_upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<()> {
        if ctx.upstream_start().is_none() {
            ctx.mark_upstream_start(Instant::now());
        }
        self.dispatch_upstream_request_filter(upstream_request, ctx)
    }

    pub(crate) fn handle_response_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Option<std::time::Duration>> {
        self.dispatch_response_body_filter(session, body, end_of_stream, ctx)
    }
}
