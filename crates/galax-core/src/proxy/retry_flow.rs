//! 上游重试生命周期驱动：处理状态码/gRPC 状态码预检、建连失败重试与代理中超时/复用连接重试。
//!
//! # 设计原理（Why）
//! 将 Pingora `upstream_response_filter`、`fail_to_connect`、`error_while_proxy` 三个重试协作钩子
//! 收敛到独立模块，与 [`super::retry::CompiledRetryPolicy`] 策略模型配对，避免与访问日志、错误响应写回混杂。

use std::time::Duration;

use pingora::http::ResponseHeader;
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;

use super::proxy_err;
use super::retry::RetryTrigger;
use crate::ProxyCtx;
use crate::engine::ProxyEngine;

impl ProxyEngine {
    /// 上游响应头刚到达时的状态码重试门控（在写回下游前触发，避免污染已发响应）。
    pub(crate) fn handle_upstream_response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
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
        peer: &HttpPeer,
        backoff: Duration,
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

    /// 上游建连失败自动重试评估。
    pub(crate) fn handle_fail_to_connect(
        &self,
        session: &mut Session,
        peer: &HttpPeer,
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
        peer: &HttpPeer,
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
}
