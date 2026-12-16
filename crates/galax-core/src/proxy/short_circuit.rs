//! 数据面短路响应与拦截指标记账。
//!
//! 统一收口控制面不可用（503）、非法 URI（400）、路由未命中（404）以及前置插件短路/Fail-Closed
//! 错误响应的写回与 Prometheus 无锁槽位记账，避免请求主流程 `filter.rs` 膨胀。

use galax_plugin::RequestInfo;
use std::borrow::Cow;

use log::{debug, error};
use pingora::proxy::Session;

use galax_plugin::{GatewayPlugin, PluginPhase};

use super::plugin_runner::RequestPluginShortCircuit;
use super::proxy_err;
use crate::ProxyCtx;
use crate::engine::ProxyEngine;
use crate::error::{GatewayErrorResponse, respond_short_circuit};

/// 统一记录一次成功写出的网关短路响应。
///
/// 指标必须由所有短路入口共用，避免插件、路由、生命周期等路径各自决定是否记账，
/// 导致部分请求在监控中完全不可见。
pub(crate) fn record_short_circuit(ctx: &ProxyCtx, session: &Session, source: &str, status: u16) {
    let route_id = ctx.route_id();
    let method = session.req_header().method.as_str();
    let metric_cache = ctx
        .matched_entry
        .as_ref()
        .map_or(&ctx.metrics.unmatched_metrics, |entry| {
            &entry.payload.metrics
        });
    metric_cache.record_short_circuit(&ctx.metrics, route_id, source, status);
    metric_cache.record_request(&ctx.metrics, route_id, method, status);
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
    /// 写回控制面不可用（启动中/停机中/故障）的 503 拒绝响应。
    pub(super) async fn respond_lifecycle_unavailable(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        reason: &str,
        message: &str,
    ) -> pingora::Result<bool> {
        let body = GatewayErrorResponse::new_json(None, "Service Unavailable", message);
        ctx.plugin.mark_short_circuit(
            503,
            Some("ControlPlane"),
            Some(Cow::Owned(reason.to_string())),
        );
        respond_short_circuit(session, 503, body, None).await?;
        record_short_circuit(ctx, session, "ControlPlane", 503);
        Ok(true)
    }

    /// 写回路由未命中的 404 短路响应并同步无锁未匹配指标。
    pub(super) async fn respond_route_not_found(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<bool> {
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
        Ok(true)
    }

    /// 统一返回 URI 规范化失败的 400 短路响应并同步短路上下文状态。
    pub(super) async fn respond_invalid_uri(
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

    /// 写回前置插件短路响应并记录对应指标。
    pub(super) async fn respond_request_plugin_short_circuit(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        short_circuit: RequestPluginShortCircuit,
    ) -> pingora::Result<bool> {
        let plugin = ctx
            .matched_entry
            .as_ref()
            .and_then(|matched| {
                matched
                    .payload
                    .plugins
                    .phase_plugin(PluginPhase::RequestFilter, short_circuit.index)
            })
            .cloned()
            .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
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
    pub(super) async fn respond_request_plugin_failure(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
        index: usize,
        error: &anyhow::Error,
    ) -> pingora::Result<bool> {
        let plugin = ctx
            .matched_entry
            .as_ref()
            .and_then(|matched| {
                matched
                    .payload
                    .plugins
                    .phase_plugin(PluginPhase::RequestFilter, index)
            })
            .cloned()
            .ok_or_else(|| pingora::Error::new_str(proxy_err::ROUTE_MISSING))?;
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
}
