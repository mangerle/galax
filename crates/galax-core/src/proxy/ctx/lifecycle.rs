//! 请求生命周期显式状态机：单源表达请求终结方式、日志分支与下游连接可复用性。

use std::borrow::Cow;

/// 本地流式响应异常中断的协议无关元信息（通过 `'static` 引用挂入状态机，仅占 8 字节）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamAbortMeta {
    /// 上游/流式异常指标标签
    pub metric_label: &'static str,
    /// 访问日志告警文案
    pub message: &'static str,
}

/// 请求生命周期状态机：单源表达请求的终结方式与连接可复用性。
///
/// # 设计原理（Why）
/// Pingora 的回调是线性但分段的（`request_filter`、`request_body_filter`、`fail_to_proxy`、
/// `logging` 等），过去用多个互斥布尔位在回调之间“打暗号”，极易出现状态组合漂移。
/// 将“路由中 / 转发上游 / 本地流式响应 / 本地托管响应 / 已短路 / 流式中断”收敛为协议无关的
/// 显式枚举后，错误响应抑制、连接复用判定、指标记账与访问日志分支全部由状态机单源推导，
/// 新增协议或本地托管路径只需迁移状态，不再在内核状态机中耦合具体协议名。
#[derive(Debug)]
pub(crate) enum RequestLifecycle {
    /// 入口阶段：尚未完成路由匹配与协议分流
    Routing,
    /// 正在代理到上游（常规 HTTP/WebSocket 或挂载流式编解码会话的透传请求）
    Proxying {
        /// 是否已计入 WebSocket 活跃连接指标（101 升级后置位，确保精确扣减）
        ws_active_counted: bool,
        /// 是否为流式长连接（如 SSE 长流，日志阶段跳过耗时直方图）
        long_connection: bool,
    },
    /// 本地流式响应（如静态文件直出：先准备资源，再提交响应头并分块写回）
    LocalStreaming(LocalStreamPhase),
    /// 本地托管响应（网关内置协议控制面或本地处理器自管响应，含长连接握手）
    LocalResponded {
        /// 响应来源标识（如 `"MCP"`）
        source: &'static str,
        /// 本地响应的 HTTP 状态码
        status: u16,
        /// 是否为长连接（如 SSE 长流，日志阶段跳过耗时直方图）
        long_connection: bool,
    },
    /// 已被网关或前置/响应体插件短路拦截（低频冷路径装箱，避免撑大热路径 `ProxyCtx` 体积）
    ShortCircuited(Box<ShortCircuitPhase>),
    /// 本地响应头已写出后，响应体流式传输失败（读文件截断或写回异常）
    StreamAborted(&'static StreamAbortMeta),
}

/// 本地流式响应的写出阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalStreamPhase {
    /// 正在解析与准备本地资源，尚未写出响应头
    Preparing,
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
    /// 进入标准上游代理生命周期。
    #[inline]
    pub(crate) fn proxying() -> Self {
        Self::Proxying {
            ws_active_counted: false,
            long_connection: false,
        }
    }

    /// 进入本地流式响应准备生命周期。
    #[inline]
    pub(crate) fn local_streaming() -> Self {
        Self::LocalStreaming(LocalStreamPhase::Preparing)
    }

    #[inline]
    pub(crate) fn short_circuited(
        status: u16,
        source: &'static str,
        reason: Option<Cow<'static, str>>,
        truncated: bool,
    ) -> Self {
        Self::ShortCircuited(Box::new(ShortCircuitPhase {
            status,
            source,
            reason,
            truncated,
        }))
    }

    #[inline]
    pub(crate) fn is_short_circuited(&self) -> bool {
        matches!(self, Self::ShortCircuited(_))
    }

    #[inline]
    pub(crate) fn is_gateway_local_response(&self) -> bool {
        self.is_short_circuited() || matches!(self, Self::LocalResponded { .. })
    }

    #[inline]
    pub(crate) fn short_circuit_status(&self) -> Option<u16> {
        match self {
            Self::ShortCircuited(phase) => Some(phase.status),
            Self::LocalResponded { status, .. } => Some(*status),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn short_circuit_plugin(&self) -> Option<&'static str> {
        match self {
            Self::ShortCircuited(phase) => Some(phase.source),
            Self::LocalResponded { source, .. } => Some(*source),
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
    pub(crate) fn mark_local_stream_committed(&mut self) {
        if matches!(self, Self::LocalStreaming(LocalStreamPhase::Preparing)) {
            *self = Self::LocalStreaming(LocalStreamPhase::Committed);
        }
    }

    #[inline]
    pub(crate) fn is_local_response_committed(&self) -> bool {
        matches!(self, Self::LocalStreaming(LocalStreamPhase::Committed))
    }

    #[inline]
    pub(crate) fn stream_abort_meta(&self) -> Option<&'static StreamAbortMeta> {
        match self {
            Self::StreamAborted(meta) => Some(meta),
            _ => None,
        }
    }

    #[inline]
    pub(crate) fn is_stream_aborted(&self) -> bool {
        self.stream_abort_meta().is_some()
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
            Self::LocalResponded {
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
