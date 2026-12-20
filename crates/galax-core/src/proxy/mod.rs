mod access_log;
pub(crate) mod ctx;
pub(crate) mod dns;
mod error_handler;
mod executor;
pub(crate) mod filter;
mod handler;
pub(crate) mod logging;
pub(crate) mod metrics_labels;
pub(crate) mod path;
pub(crate) mod peer;
pub(crate) mod plugin_runner;
pub(crate) mod request_body;
pub(crate) mod retry;
mod retry_flow;
pub(crate) mod short_circuit;
pub(crate) mod static_files;
pub(crate) mod static_http;
pub(crate) mod timeout;

pub use access_log::set_access_log_query_policy;
pub use ctx::ProxyCtx;

/// 数据面代理阶段统一错误码常量，供 `peer` 构造与 `logging` 分类共用，
/// 彻底消除两处手写魔法字符串不一致或遗漏分支的风险。
pub(crate) mod proxy_err {
    pub(crate) const NO_AVAILABLE_INSTANCE: &str = "NoAvailableInstance";
    pub(crate) const LOAD_BALANCER_ERROR: &str = "LoadBalancerError";
    pub(crate) const ROUTE_MISSING: &str = "RouteMissing";
    pub(crate) const DNS_RESOLVE_FAILED: &str = "DNSResolveFailed";
    pub(crate) const DNS_RESOLVE_TIMED_OUT: &str = "DNSResolveTimedOut";
    pub(crate) const INVALID_PORT: &str = "InvalidPort";
    pub(crate) const INVALID_IPV6_LITERAL: &str = "InvalidIpv6Literal";
    pub(crate) const MCP_UPSTREAM_MISSING: &str = "McpUpstreamMissing";
    pub(crate) const MCP_UPSTREAM_MUST_BE_LB_SERVICE: &str = "McpUpstreamMustBeLbService";
    pub(crate) const MCP_UPSTREAM_CANNOT_BE_MCP_SCHEME: &str = "McpUpstreamCannotBeMcpScheme";
    pub(crate) const MCP_ROUTE_DIRECT_PROXY_FORBIDDEN: &str = "McpRouteDirectProxyForbidden";
    pub(crate) const PLUGIN_UPSTREAM_PEER_FILTER_ERROR: &str = "PluginUpstreamPeerFilterError";
    pub(crate) const STATIC_ROUTE_NO_UPSTREAM: &str = "StaticRouteNoUpstream";
    pub(crate) const RETRY_ON_STATUS: &str = "RetryOnStatus";
}

use std::time::Duration;

use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;

use crate::engine::ProxyEngine;

#[async_trait]
impl ProxyHttp for ProxyEngine {
    type CTX = ProxyCtx;

    fn new_ctx(&self) -> Self::CTX {
        ProxyCtx::new(self.resources.metrics.clone())
    }

    /// 2. 目标主机 IP 挑选与 HttpPeer 构建阶段
    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        self.handle_upstream_peer(session, ctx).await
    }

    /// 1. 路由检索与过滤器链驱动阶段
    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<bool> {
        self.handle_request_filter(session, ctx).await
    }

    /// 0. 请求最早期埋点阶段
    async fn early_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        self.handle_early_request_filter(session, ctx)
    }

    /// 2.1 上游连接就绪回调（区分新建连接与连接池复用）
    async fn connected_to_upstream(
        &self,
        _session: &mut Session,
        reused: bool,
        peer: &HttpPeer,
        #[cfg(unix)] _fd: std::os::unix::io::RawFd,
        #[cfg(windows)] _sock: std::os::windows::io::RawSocket,
        _digest: Option<&pingora::protocols::Digest>,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        ctx.upstream_reused = Some(reused);
        ctx.metrics.upstream_connections_counter(reused).inc();
        log::debug!(
            "[{}] 上游连接就绪: peer={}, reused={}",
            ctx.request_id_str(),
            peer._address,
            reused
        );
        Ok(())
    }

    /// 3. 请求体过滤阶段
    async fn request_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        self.handle_request_body_filter(session, body, end_of_stream, ctx)
            .await
    }

    /// 3.1 上游请求过滤阶段
    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut pingora::http::RequestHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        self.handle_upstream_request_filter(session, upstream_request, ctx)
    }

    /// 3.2 上游响应头到达过滤阶段（用于在写回下游前评估状态码重试）
    async fn upstream_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        self.handle_upstream_response_filter(session, upstream_response, ctx)
    }

    /// 4. 响应过滤阶段
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        self.handle_response_filter(session, upstream_response, ctx)
    }

    /// 4.1 响应体过滤阶段
    fn response_body_filter(
        &self,
        session: &mut Session,
        body: &mut Option<bytes::Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Option<Duration>> {
        self.handle_response_body_filter(session, body, end_of_stream, ctx)
    }

    /// 5. 请求日志阶段
    async fn logging(
        &self,
        session: &mut Session,
        e: Option<&pingora::Error>,
        ctx: &mut Self::CTX,
    ) {
        self.handle_logging(session, e, ctx);
    }

    /// 插件在 body 过滤阶段已写完短路响应(如请求体超限)时,错误仅用于终止转发流程,
    /// 不是真实代理故障:吞掉 "Fail to proxy" 伪错误日志。
    fn suppress_error_log(&self, _session: &Session, ctx: &Self::CTX, _e: &pingora::Error) -> bool {
        ctx.suppress_proxy_error_log()
    }

    /// 建连重试已由 `fail_to_connect` 记录结构化中文重试日志，抑制 Pingora 0.9.1 内置的
    /// `UpstreamRetry` 重复告警日志，避免同一重试事件在日志流中被双重记录。
    fn suppress_proxy_warn_log(
        &self,
        _session: &Session,
        ctx: &Self::CTX,
        _error: &pingora::Error,
        context: pingora::proxy::ProxyWarnLogContext,
    ) -> bool {
        matches!(context, pingora::proxy::ProxyWarnLogContext::UpstreamRetry)
            && ctx.upstream_retry_count > 0
    }

    /// 6. 上游建连失败自动重试阶段
    fn fail_to_connect(
        &self,
        session: &mut Session,
        peer: &HttpPeer,
        ctx: &mut Self::CTX,
        e: pingora::BError,
    ) -> pingora::BError {
        self.handle_fail_to_connect(session, peer, ctx, e)
    }

    /// 6.1 代理过程错误与状态码/超时重试评估阶段
    fn error_while_proxy(
        &self,
        peer: &HttpPeer,
        session: &mut Session,
        e: pingora::BError,
        ctx: &mut Self::CTX,
        client_reused: bool,
    ) -> pingora::BError {
        self.handle_error_while_proxy(peer, session, e, ctx, client_reused)
    }

    /// 7. 统一错误代理阶段
    async fn fail_to_proxy(
        &self,
        session: &mut Session,
        e: &pingora::Error,
        ctx: &mut Self::CTX,
    ) -> pingora::proxy::FailToProxy
    where
        Self::CTX: Send + Sync,
    {
        self.handle_fail_to_proxy(session, e, ctx).await
    }
}
