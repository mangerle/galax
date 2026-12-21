//! 请求生命周期显式状态机：单源表达请求终结方式、日志分支与下游连接可复用性。

use std::borrow::Cow;

use crate::engine::RouteExecutor;

/// 请求生命周期状态机：单源表达请求的终结方式与连接可复用性。
///
/// # 设计原理（Why）
/// Pingora 的回调是线性但分段的（`request_filter`、`request_body_filter`、`fail_to_proxy`、
/// `logging` 等），过去用多个互斥布尔位在回调之间“打暗号”，极易出现状态组合漂移。
/// 将“路由中 / 转发上游 / 本地静态 / MCP 控制面 / 已短路 / 流式中断”收敛为显式枚举后，
/// 错误响应抑制、连接复用判定、指标记账与访问日志分支全部由状态机单源推导，新增协议
/// 或短路路径只需迁移状态，不再维护跨回调布尔位的一致性。
#[derive(Debug)]
pub(crate) enum RequestLifecycle {
    /// 入口阶段：尚未完成路由匹配与协议分流
    Routing,
    /// 正在代理到上游（HTTP/WebSocket、MCP 或 gRPC 转码转发）
    Proxying {
        /// 是否已计入 WebSocket 活跃连接指标（101 升级后置位，确保精确扣减）
        ws_active_counted: bool,
        /// 是否为流式长连接（如 gRPC Server Streaming 转 SSE，日志阶段跳过耗时直方图）
        long_connection: bool,
    },
    /// 本地静态资源响应
    LocalStatic(LocalStaticPhase),
    /// MCP 控制面本地响应（含 SSE 长连接）
    McpControl {
        /// 本地控制面响应的 HTTP 状态码
        status: u16,
        /// 是否为 SSE 长连接（日志阶段跳过耗时直方图）
        long_connection: bool,
    },
    /// 已被网关或前置/响应体插件短路拦截
    ShortCircuited(ShortCircuitPhase),
    /// 本地响应头已写出后，响应体流式传输失败（读文件截断或写回异常）
    StreamAborted,
}

/// 本地静态资源响应的写出阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalStaticPhase {
    /// 正在解析与打开文件，尚未写出响应头
    Resolving,
    /// 响应头已写出（响应体可能仍在流式传输）
    Committed,
}

/// 短路拦截的终态细节。
#[derive(Debug, Clone)]
pub(crate) struct ShortCircuitPhase {
    /// 短路响应状态码
    pub status: u16,
    /// 短路来源（网关子模块名或插件静态名称）
    pub source: &'static str,
    /// 短路原因（可选）
    pub reason: Option<Cow<'static, str>>,
    /// 是否在响应体阶段被截断（下游已收到部分流，连接不可复用）
    pub truncated: bool,
}

impl RequestLifecycle {
    /// 路由命中后按协议执行器进入初始生命周期状态。
    #[inline]
    pub(crate) fn for_executor(executor: RouteExecutor) -> Self {
        match executor {
            RouteExecutor::Static => Self::LocalStatic(LocalStaticPhase::Resolving),
            RouteExecutor::Http | RouteExecutor::Mcp | RouteExecutor::GrpcTranscode => {
                Self::Proxying {
                    ws_active_counted: false,
                    long_connection: false,
                }
            }
        }
    }

    #[inline]
    pub(crate) fn short_circuited(
        status: u16,
        source: &'static str,
        reason: Option<Cow<'static, str>>,
        truncated: bool,
    ) -> Self {
        Self::ShortCircuited(ShortCircuitPhase {
            status,
            source,
            reason,
            truncated,
        })
    }

    #[inline]
    pub(crate) fn is_short_circuited(&self) -> bool {
        matches!(self, Self::ShortCircuited(_))
    }

    #[inline]
    pub(crate) fn is_gateway_local_response(&self) -> bool {
        self.is_short_circuited() || matches!(self, Self::McpControl { .. })
    }

    #[inline]
    pub(crate) fn short_circuit_status(&self) -> Option<u16> {
        match self {
            Self::ShortCircuited(phase) => Some(phase.status),
            Self::McpControl { status, .. } => Some(*status),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn short_circuit_plugin(&self) -> Option<&'static str> {
        match self {
            Self::ShortCircuited(phase) => Some(phase.source),
            Self::McpControl { .. } => Some("MCP"),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn short_circuit_reason(&self) -> Option<&str> {
        match self {
            Self::ShortCircuited(phase) => phase.reason.as_deref(),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn mark_local_static_committed(&mut self) {
        if matches!(self, Self::LocalStatic(LocalStaticPhase::Resolving)) {
            *self = Self::LocalStatic(LocalStaticPhase::Committed);
        }
    }

    #[inline]
    pub(crate) fn is_local_response_committed(&self) -> bool {
        matches!(self, Self::LocalStatic(LocalStaticPhase::Committed))
    }

    #[inline]
    pub(crate) fn is_stream_aborted(&self) -> bool {
        matches!(self, Self::StreamAborted)
    }

    #[inline]
    pub(crate) fn ws_active_counted(&self) -> bool {
        matches!(
            self,
            Self::Proxying {
                ws_active_counted: true,
                ..
            }
        )
    }

    #[inline]
    pub(crate) fn mark_ws_active_counted(&mut self) {
        if let Self::Proxying {
            ws_active_counted, ..
        } = self
        {
            *ws_active_counted = true;
        }
    }

    #[inline]
    pub(crate) fn mark_long_connection(&mut self) {
        if let Self::Proxying {
            long_connection, ..
        } = self
        {
            *long_connection = true;
        }
    }

    #[inline]
    pub(crate) fn is_long_connection(&self) -> bool {
        matches!(
            self,
            Self::McpControl {
                long_connection: true,
                ..
            } | Self::Proxying {
                long_connection: true,
                ..
            }
        )
    }

    #[inline]
    pub(crate) fn suppress_proxy_error_log(&self) -> bool {
        self.is_gateway_local_response()
            || self.is_local_response_committed()
            || self.is_stream_aborted()
    }
}
