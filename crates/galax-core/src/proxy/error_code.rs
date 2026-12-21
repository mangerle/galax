//! 数据面代理内部错误码枚举（单源驱动 Pingora 错误转换、HTTP 状态映射与连接复用判定）。
//!
//! # 设计原理（Why）
//! 过去以 14 个 `&'static str` 魔法常量在 `peer`/`dns`/`mcp`/`retry_flow` 与 `error_handler`
//! 之间传递，导致 `classify_proxy_error` 与 `can_reuse_downstream` 两处手工 `matches!` 出现
//! 静默漂移。收敛为强类型枚举后，由编译器穷尽校验保证每个错误变体在状态码分类、中文文案
//! 与连接复用策略上保持唯一事实源。

use pingora::BError;
use pingora::{Error, ErrorType};

/// 数据面代理阶段强类型错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProxyErrorCode {
    /// 负载均衡器无可用健康实例
    NoAvailableInstance,
    /// 负载均衡器初始化或查找异常
    LoadBalancerError,
    /// 请求上下文缺失已匹配路由
    RouteMissing,
    /// 上游域名 DNS 解析失败或结果为空
    DnsResolveFailed,
    /// 上游域名 DNS 解析超时
    DnsResolveTimedOut,
    /// 直连上游目标端口非法
    InvalidPort,
    /// 直连上游 IPv6 字面量格式非法
    InvalidIpv6Literal,
    /// MCP 数据面缺少上游服务配置
    McpUpstreamMissing,
    /// MCP 上游必须配置为 `lb://` 服务
    McpUpstreamMustBeLbService,
    /// MCP 上游禁止递归指向 `mcp://`
    McpUpstreamCannotBeMcpScheme,
    /// MCP 路由禁止走普通 HTTP 直连代理路径
    McpRouteDirectProxyForbidden,
    /// 插件 `upstream_peer_filter` 按 Fail-Closed 中止选点
    PluginUpstreamPeerFilterError,
    /// 静态资源路由不应进入上游选点流程
    StaticRouteNoUpstream,
    /// 上游响应命中状态码重试规则（内部触发 `error_while_proxy` 重试信号）
    RetryOnStatus,
    /// gRPC 转码请求体超过单请求大小上限（413）
    GrpcRequestBodyTooLarge,
    /// gRPC 转码请求体触发全局内存预算耗尽（503）
    GrpcBodyBudgetExhausted,
    /// gRPC 转码请求体编码失败（400）
    GrpcRequestEncodeFailed,
}

impl ProxyErrorCode {
    /// 返回与 Pingora `ErrorType::Custom(&'static str)` 对应的稳定标识串。
    #[inline]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NoAvailableInstance => "NoAvailableInstance",
            Self::LoadBalancerError => "LoadBalancerError",
            Self::RouteMissing => "RouteMissing",
            Self::DnsResolveFailed => "DNSResolveFailed",
            Self::DnsResolveTimedOut => "DNSResolveTimedOut",
            Self::InvalidPort => "InvalidPort",
            Self::InvalidIpv6Literal => "InvalidIpv6Literal",
            Self::McpUpstreamMissing => "McpUpstreamMissing",
            Self::McpUpstreamMustBeLbService => "McpUpstreamMustBeLbService",
            Self::McpUpstreamCannotBeMcpScheme => "McpUpstreamCannotBeMcpScheme",
            Self::McpRouteDirectProxyForbidden => "McpRouteDirectProxyForbidden",
            Self::PluginUpstreamPeerFilterError => "PluginUpstreamPeerFilterError",
            Self::StaticRouteNoUpstream => "StaticRouteNoUpstream",
            Self::RetryOnStatus => "RetryOnStatus",
            Self::GrpcRequestBodyTooLarge => "GrpcRequestBodyTooLarge",
            Self::GrpcBodyBudgetExhausted => "GrpcBodyBudgetExhausted",
            Self::GrpcRequestEncodeFailed => "GrpcRequestEncodeFailed",
        }
    }

    /// 从 Pingora `ErrorType` 反向解析内部代理错误码。
    #[inline]
    pub(crate) fn from_error_type(etype: &ErrorType) -> Option<Self> {
        let ErrorType::Custom(code) = etype else {
            return None;
        };
        match *code {
            "NoAvailableInstance" => Some(Self::NoAvailableInstance),
            "LoadBalancerError" => Some(Self::LoadBalancerError),
            "RouteMissing" => Some(Self::RouteMissing),
            "DNSResolveFailed" => Some(Self::DnsResolveFailed),
            "DNSResolveTimedOut" => Some(Self::DnsResolveTimedOut),
            "InvalidPort" => Some(Self::InvalidPort),
            "InvalidIpv6Literal" => Some(Self::InvalidIpv6Literal),
            "McpUpstreamMissing" => Some(Self::McpUpstreamMissing),
            "McpUpstreamMustBeLbService" => Some(Self::McpUpstreamMustBeLbService),
            "McpUpstreamCannotBeMcpScheme" => Some(Self::McpUpstreamCannotBeMcpScheme),
            "McpRouteDirectProxyForbidden" => Some(Self::McpRouteDirectProxyForbidden),
            "PluginUpstreamPeerFilterError" => Some(Self::PluginUpstreamPeerFilterError),
            "StaticRouteNoUpstream" => Some(Self::StaticRouteNoUpstream),
            "RetryOnStatus" => Some(Self::RetryOnStatus),
            "GrpcRequestBodyTooLarge" => Some(Self::GrpcRequestBodyTooLarge),
            "GrpcBodyBudgetExhausted" => Some(Self::GrpcBodyBudgetExhausted),
            "GrpcRequestEncodeFailed" => Some(Self::GrpcRequestEncodeFailed),
            _ => None,
        }
    }

    /// 返回本地请求/配额短路错误的统一指标来源标签（单源驱动 `error_handler` 与 `logging`）。
    ///
    /// 返回 `Some(source)` 表示属于客户端请求校验或网关本地配额范畴，非上游故障，
    /// 不应计入 `upstream_error` 或触发熔断器 `on_proxy_error`。
    #[inline]
    pub(crate) const fn local_short_circuit_source(self) -> Option<&'static str> {
        match self {
            Self::GrpcRequestBodyTooLarge
            | Self::GrpcBodyBudgetExhausted
            | Self::GrpcRequestEncodeFailed => Some("grpc_transcode"),
            _ => None,
        }
    }

    /// 构造对应的 Pingora `BError`。
    #[inline]
    pub(crate) fn into_pingora_error(self) -> BError {
        Error::new_str(self.as_str())
    }

    /// 判断发生该错误时下游 TCP 连接是否仍可安全复用。
    ///
    /// Peer 选择与配置校验期错误全部发生在建连之前，下游请求流未受污染，可安全复用；
    /// 其余发生在转发或重试流转后的错误需关闭连接以防半截流串流。
    #[inline]
    pub(crate) const fn can_reuse_downstream(self) -> bool {
        match self {
            Self::NoAvailableInstance
            | Self::LoadBalancerError
            | Self::PluginUpstreamPeerFilterError
            | Self::RouteMissing
            | Self::DnsResolveFailed
            | Self::DnsResolveTimedOut
            | Self::InvalidPort
            | Self::InvalidIpv6Literal
            | Self::McpUpstreamMissing
            | Self::McpUpstreamMustBeLbService
            | Self::McpUpstreamCannotBeMcpScheme
            | Self::McpRouteDirectProxyForbidden => true,
            Self::StaticRouteNoUpstream
            | Self::RetryOnStatus
            | Self::GrpcRequestBodyTooLarge
            | Self::GrpcBodyBudgetExhausted
            | Self::GrpcRequestEncodeFailed => false,
        }
    }

    /// 将内部错误码映射为 `(HTTP 状态码, 对外错误码, 中文错误描述)`。
    pub(crate) fn classify(self, target_service: &str) -> (u16, &'static str, String) {
        match self {
            Self::NoAvailableInstance => (
                503,
                "NO_AVAILABLE_INSTANCE",
                format!("服务 [{target_service}] 当前没有可用的健康节点实例"),
            ),
            Self::LoadBalancerError => (
                503,
                "LOAD_BALANCER_ERROR",
                format!("服务 [{target_service}] 负载均衡器初始化或选点异常"),
            ),
            Self::PluginUpstreamPeerFilterError => (
                503,
                "UPSTREAM_PEER_FILTER_ERROR",
                format!("服务 [{target_service}] 上游节点过滤插件执行失败，已中止选点"),
            ),
            Self::DnsResolveFailed
            | Self::DnsResolveTimedOut
            | Self::InvalidPort
            | Self::InvalidIpv6Literal => (
                502,
                "UPSTREAM_RESOLVE_FAILED",
                format!("解析上游服务 [{target_service}] 地址失败,请检查服务配置与 DNS 状态"),
            ),
            Self::McpUpstreamMissing
            | Self::McpUpstreamMustBeLbService
            | Self::McpUpstreamCannotBeMcpScheme
            | Self::McpRouteDirectProxyForbidden => (
                503,
                "MCP_UPSTREAM_MISSING",
                format!(
                    "MCP 服务 [{target_service}] 的 upstream 未配置或必须为 lb:// 负载均衡服务"
                ),
            ),
            Self::RetryOnStatus => (
                502,
                "UPSTREAM_RETRY_EXHAUSTED",
                format!("上游服务 [{target_service}] 返回可重试异常状态且无法继续重试"),
            ),
            Self::GrpcRequestBodyTooLarge => (
                413,
                "PAYLOAD_TOO_LARGE",
                format!("gRPC 转码服务 [{target_service}] 请求体大小超过允许上限"),
            ),
            Self::GrpcBodyBudgetExhausted => (
                503,
                "BODY_BUDGET_EXHAUSTED",
                format!("gRPC 转码服务 [{target_service}] 触发全局 Body 内存配额上限，请稍后重试"),
            ),
            Self::GrpcRequestEncodeFailed => (
                400,
                "GRPC_TRANSCODE_ENCODE_FAILED",
                format!("gRPC 转码服务 [{target_service}] 请求参数或 JSON 体编码失败"),
            ),
            Self::RouteMissing | Self::StaticRouteNoUpstream => (
                500,
                "GATEWAY_INTERNAL_ERROR",
                format!("网关代理服务 [{target_service}] 过程中遭遇内部异常"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_variants_roundtrip_through_pingora_error() {
        let all = [
            ProxyErrorCode::NoAvailableInstance,
            ProxyErrorCode::LoadBalancerError,
            ProxyErrorCode::RouteMissing,
            ProxyErrorCode::DnsResolveFailed,
            ProxyErrorCode::DnsResolveTimedOut,
            ProxyErrorCode::InvalidPort,
            ProxyErrorCode::InvalidIpv6Literal,
            ProxyErrorCode::McpUpstreamMissing,
            ProxyErrorCode::McpUpstreamMustBeLbService,
            ProxyErrorCode::McpUpstreamCannotBeMcpScheme,
            ProxyErrorCode::McpRouteDirectProxyForbidden,
            ProxyErrorCode::PluginUpstreamPeerFilterError,
            ProxyErrorCode::StaticRouteNoUpstream,
            ProxyErrorCode::RetryOnStatus,
            ProxyErrorCode::GrpcRequestBodyTooLarge,
            ProxyErrorCode::GrpcBodyBudgetExhausted,
            ProxyErrorCode::GrpcRequestEncodeFailed,
        ];
        for code in all {
            let err = code.into_pingora_error();
            assert_eq!(ProxyErrorCode::from_error_type(err.etype()), Some(code));
            let (status, err_code, msg) = code.classify("orders");
            assert!((400..=504).contains(&status));
            assert!(!err_code.is_empty());
            assert!(msg.contains("orders"));
        }

        assert_eq!(
            ProxyErrorCode::GrpcRequestBodyTooLarge.local_short_circuit_source(),
            Some("grpc_transcode")
        );
        assert_eq!(
            ProxyErrorCode::GrpcBodyBudgetExhausted.local_short_circuit_source(),
            Some("grpc_transcode")
        );
        assert_eq!(
            ProxyErrorCode::GrpcRequestEncodeFailed.local_short_circuit_source(),
            Some("grpc_transcode")
        );
        assert_eq!(
            ProxyErrorCode::NoAvailableInstance.local_short_circuit_source(),
            None
        );
        assert_eq!(
            ProxyErrorCode::LoadBalancerError.local_short_circuit_source(),
            None
        );
        assert_eq!(
            ProxyErrorCode::DnsResolveFailed.local_short_circuit_source(),
            None
        );
        assert_eq!(
            ProxyErrorCode::RetryOnStatus.local_short_circuit_source(),
            None
        );
    }
}
