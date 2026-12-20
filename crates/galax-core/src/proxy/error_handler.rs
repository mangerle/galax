//! 代理失败分类、错误响应写回与下游连接复用决策。
//!
//! # 设计原理（Why）
//! 将 Pingora `fail_to_proxy` 阶段的错误分类、上游错误指标记账、熔断器 `on_proxy_error` 回调
//! 与协议错误响应写回从 `logging.rs` 中剥离，使错误处理与请求收尾日志职责边界清晰。

use galax_plugin::{PluginCtx, PluginPhase};
use pingora::proxy::{FailToProxy, Session};

use super::ctx::{LocalStaticPhase, RequestLifecycle};
use super::executor::ProxyErrorInfo;
use super::proxy_err;
use crate::ProxyCtx;
use crate::engine::ProxyEngine;

impl ProxyEngine {
    /// 统一代理失败兜底阶段：按生命周期状态机、错误源与错误码写回响应并决定下游连接是否可复用。
    pub(crate) async fn handle_fail_to_proxy(
        &self,
        session: &mut Session,
        e: &pingora::Error,
        ctx: &mut ProxyCtx,
    ) -> FailToProxy {
        match ctx.lifecycle() {
            RequestLifecycle::StreamAborted
            | RequestLifecycle::LocalStatic(LocalStaticPhase::Committed) => {
                // 本地响应头已写出后失败（多为下游中断或文件截断），不能再拼装错误响应；
                // 关闭连接防止半截流进入复用连接池造成串流。
                return FailToProxy {
                    error_code: 0,
                    can_reuse_downstream: false,
                };
            }
            RequestLifecycle::ShortCircuited(phase) => {
                // 短路响应已由网关完整写出（或响应体截断），错误仅用于终止 Pingora 流程：
                // 完整响应可复用连接；截断响应下游已收到部分损坏流，必须强制关闭连接。
                return FailToProxy {
                    error_code: 0,
                    can_reuse_downstream: !phase.truncated,
                };
            }
            RequestLifecycle::McpControl { .. } => {
                // MCP 控制面本地响应（含 SSE 握手）写回失败时可能已写出部分流，异常关闭连接。
                return FailToProxy {
                    error_code: 0,
                    can_reuse_downstream: false,
                };
            }
            _ => {}
        }

        let target_service = ctx.target_service().to_string();
        let (status_code, err_code, err_msg) = Self::classify_proxy_error(e, &target_service);

        // 捕获「响应头是否已到达」:
        // - 若上游从未响应(responded=false)，记录上游错误指标并将 upstream_status 置为 502/503/504；
        // - 若响应头已成功到达(responded=true)，保留上游真实状态码(如 200)，避免因下游断开被错误覆写为 502。
        let responded = ctx.upstream_status().is_some();

        if !responded {
            let error_type = match status_code {
                502 => "connect_upstream_failed",
                503 => "no_available_instance",
                504 => "upstream_timeout",
                _ => "internal_error",
            };
            let metric_cache = ctx
                .matched_entry
                .as_ref()
                .map_or(&ctx.metrics.unmatched_metrics, |entry| {
                    &entry.payload.metrics
                });
            metric_cache.record_upstream_error(&ctx.metrics, ctx.route_id(), error_type);
            ctx.set_upstream_status(status_code);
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

        // fail_to_proxy 回调：仅在「上游从未响应且错误源非下游侧」时通知熔断器等插件计入失败统计。
        if !responded && !matches!(e.esource(), pingora::ErrorSource::Downstream) {
            let ProxyCtx {
                core,
                plugin: plugin_state,
                matched_entry,
                ..
            } = &mut *ctx;
            if let Some(matched) = matched_entry.as_ref() {
                let mut plugin_ctx =
                    PluginCtx::new(ProxyCtx::build_view(core, Some(matched)), plugin_state);
                for (slot, plugin) in matched
                    .payload
                    .plugins
                    .phase_plugins(PluginPhase::OnProxyError)
                {
                    plugin_ctx.set_active_slot(slot);
                    if let Err(err) = plugin.on_proxy_error(&mut plugin_ctx) {
                        log::warn!(
                            "插件 [{}] on_proxy_error 执行失败: {:?}",
                            plugin.name(),
                            err
                        );
                    }
                }
            }
        }

        // peer 选择期错误全部发生在建连之前，下游连接未受影响，可安全复用；其余需断连。
        let can_reuse_downstream = matches!(
            e.etype(),
            pingora::ErrorType::Custom(proxy_err::NO_AVAILABLE_INSTANCE)
                | pingora::ErrorType::Custom(proxy_err::LOAD_BALANCER_ERROR)
                | pingora::ErrorType::Custom(proxy_err::PLUGIN_UPSTREAM_PEER_FILTER_ERROR)
                | pingora::ErrorType::Custom(proxy_err::ROUTE_MISSING)
                | pingora::ErrorType::Custom(proxy_err::DNS_RESOLVE_FAILED)
                | pingora::ErrorType::Custom(proxy_err::DNS_RESOLVE_TIMED_OUT)
                | pingora::ErrorType::Custom(proxy_err::INVALID_PORT)
                | pingora::ErrorType::Custom(proxy_err::INVALID_IPV6_LITERAL)
                | pingora::ErrorType::Custom(proxy_err::MCP_UPSTREAM_MISSING)
                | pingora::ErrorType::Custom(proxy_err::MCP_UPSTREAM_MUST_BE_LB_SERVICE)
                | pingora::ErrorType::Custom(proxy_err::MCP_UPSTREAM_CANNOT_BE_MCP_SCHEME)
                | pingora::ErrorType::Custom(proxy_err::MCP_ROUTE_DIRECT_PROXY_FORBIDDEN)
        );
        FailToProxy {
            error_code: status_code,
            can_reuse_downstream,
        }
    }

    /// 将 Pingora 代理错误分类为 `(HTTP 状态码, 错误码, 中文消息)`。
    fn classify_proxy_error(
        e: &pingora::Error,
        target_service: &str,
    ) -> (u16, &'static str, String) {
        match e.esource() {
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
            _ if matches!(
                e.etype(),
                pingora::ErrorType::Custom(proxy_err::NO_AVAILABLE_INSTANCE)
            ) =>
            {
                (
                    503,
                    "NO_AVAILABLE_INSTANCE",
                    format!("服务 [{}] 当前没有可用的健康节点实例", target_service),
                )
            }
            _ if matches!(
                e.etype(),
                pingora::ErrorType::Custom(proxy_err::DNS_RESOLVE_FAILED)
                    | pingora::ErrorType::Custom(proxy_err::DNS_RESOLVE_TIMED_OUT)
                    | pingora::ErrorType::Custom(proxy_err::INVALID_PORT)
                    | pingora::ErrorType::Custom(proxy_err::INVALID_IPV6_LITERAL)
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
            _ if matches!(
                e.etype(),
                pingora::ErrorType::Custom(proxy_err::MCP_UPSTREAM_MISSING)
                    | pingora::ErrorType::Custom(proxy_err::MCP_UPSTREAM_MUST_BE_LB_SERVICE)
                    | pingora::ErrorType::Custom(proxy_err::MCP_UPSTREAM_CANNOT_BE_MCP_SCHEME)
                    | pingora::ErrorType::Custom(proxy_err::MCP_ROUTE_DIRECT_PROXY_FORBIDDEN)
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

    /// 按当前路由协议执行器分派写回代理错误响应。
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
                ProxyErrorInfo {
                    status_code,
                    err_code,
                    err_msg,
                    responded,
                },
            )
            .await
    }
}
