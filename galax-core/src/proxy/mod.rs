pub mod filter;
pub mod logging;
pub mod peer;
pub mod timeout;

use std::time::Duration;

use async_trait::async_trait;
use pingora::http::ResponseHeader;
use pingora::proxy::{ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;

use galax_plugin::GatewayCtx;

use crate::engine::Gateway;

#[async_trait]
impl ProxyHttp for Gateway {
    type CTX = GatewayCtx;

    fn new_ctx(&self) -> Self::CTX {
        GatewayCtx {
            matched_route: None,
            path_params: Vec::new(),
            target_instance: None,
            plugins: None,
            request_start: None,
            upstream_start: None,
            upstream_status: None,
            short_circuited: false,
            is_websocket: false,
            is_long_connection: false,
            has_incremented_ws_active: false,
            protocol_state: None,
            request_body_bytes: 0,
            response_body_bytes: 0,
            request_body_hasher: None,
            request_body_buffer: None,
            original_path: None,
            original_query: None,
            breaker_probe: false,
            breaker_probe_started_at: None,
        }
    }

    /// 0. 请求最早期埋点阶段
    async fn early_request_filter(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        self.handle_early_request_filter(session, ctx).await
    }

    /// 1. 路由检索与过滤器链驱动阶段
    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<bool> {
        self.handle_request_filter(session, ctx).await
    }

    /// 2. 目标主机 IP 挑选与 HttpPeer 构建阶段
    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        self.handle_upstream_peer(session, ctx).await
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
            .await
    }

    /// 4. 响应过滤阶段
    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()> {
        self.handle_response_filter(session, upstream_response, ctx)
            .await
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
        self.handle_logging(session, e, ctx).await;
    }

    /// 6. 统一错误代理阶段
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

    /// 插件在 body 过滤阶段已写完短路响应(如请求体超限)时,错误仅用于终止转发流程,
    /// 不是真实代理故障:吞掉 "Fail to proxy" 伪错误日志。
    fn suppress_error_log(&self, _session: &Session, ctx: &Self::CTX, _e: &pingora::Error) -> bool {
        ctx.short_circuited
    }
}
