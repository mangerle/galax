use std::collections::HashMap;

use thiserror::Error;

use crate::DiscoveryErrorKind;

/// Eureka 拉取与解析领域错误。
#[derive(Debug, Error)]
pub(crate) enum EurekaFetchError {
    /// 未配置任何可请求的 Eureka 地址。
    #[error("未配置任何 Eureka URL")]
    NoUrls,
    /// 单个 URL 的 HTTP 请求或响应读取失败。
    #[error("请求 Eureka URL [{url}] 失败: {details}")]
    Request { url: String, details: String },
    /// Eureka 返回非成功状态码。
    #[error("Eureka URL [{url}] 返回错误状态码: {status}")]
    Status { url: String, status: u16 },
    /// 响应体超过安全上限。
    #[error("Eureka 响应体超过 {limit} 字节上限，已拒绝解析")]
    BodyTooLarge { limit: usize },
    /// 响应体不是合法 UTF-8。
    #[error("Eureka 响应体不是合法 UTF-8: {details}")]
    InvalidUtf8 { details: String },
    /// JSON 反序列化失败。
    #[error("解码 Eureka JSON 响应失败: {details}")]
    Decode { details: String },
    /// 所有配置 URL 均不可用。
    #[error("所有 Eureka URL 均不可达: {details}")]
    AllUnavailable { details: String },
}

impl EurekaFetchError {
    /// 映射为统一发现错误类别，供调用方按可恢复性决策。
    pub(crate) fn kind(&self) -> DiscoveryErrorKind {
        match self {
            Self::NoUrls
            | Self::Request { .. }
            | Self::Status { .. }
            | Self::AllUnavailable { .. } => DiscoveryErrorKind::Unavailable,
            Self::BodyTooLarge { .. } | Self::InvalidUtf8 { .. } | Self::Decode { .. } => {
                DiscoveryErrorKind::Protocol
            }
        }
    }
}

pub(crate) type FetchAppsResult =
    Result<(Option<String>, HashMap<String, Vec<crate::ServiceInstance>>), EurekaFetchError>;
