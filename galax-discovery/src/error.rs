use std::fmt::{Display, Formatter};

use thiserror::Error;

/// 发现源操作失败类别。
///
/// 供日志分级、告警与调用方按可恢复性决策使用；具体文案仍放在 `details`，
/// 避免错误枚举随协议细节无限膨胀。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryErrorKind {
    /// 操作超时。
    Timeout,
    /// 远端不可达或暂时不可用。
    Unavailable,
    /// 协议响应非法或解析失败。
    Protocol,
    /// 认证失败或权限不足。
    Unauthorized,
    /// 目标资源不存在。
    NotFound,
    /// 其他未分类错误。
    Other,
}

impl Display for DiscoveryErrorKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::Timeout => "超时",
            Self::Unavailable => "不可用",
            Self::Protocol => "协议错误",
            Self::Unauthorized => "未授权",
            Self::NotFound => "不存在",
            Self::Other => "其他",
        };
        formatter.write_str(label)
    }
}

/// 复合服务发现客户端领域错误。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum DiscoveryError {
    /// 所有适用子源均无法返回指定服务实例。
    #[error("复合服务发现客户端获取服务实例全部失败: {details}")]
    AllInstancesFailed { details: String },
    /// 获取服务列表时至少一个子源失败，拒绝返回不完整集合。
    #[error("复合服务发现客户端获取服务列表失败: {details}")]
    ServicesFailed { details: String },
    /// 单个发现源的具体操作失败。
    #[error("服务发现源 [{source_id}] 执行 {operation} 失败({kind}): {details}")]
    OperationFailed {
        source_id: String,
        operation: String,
        kind: DiscoveryErrorKind,
        details: String,
    },
}

impl DiscoveryError {
    /// 将内部 `anyhow` 错误收敛为领域错误，并保留来源和操作上下文。
    pub fn from_anyhow(
        source_id: impl Into<String>,
        operation: impl Into<String>,
        error: anyhow::Error,
    ) -> Self {
        Self::OperationFailed {
            source_id: source_id.into(),
            operation: operation.into(),
            kind: DiscoveryErrorKind::Other,
            details: format!("{error:#}"),
        }
    }

    /// 将单个源操作错误归属到配置源 ID，保留操作、类别与详情。
    ///
    /// 协议后端通常只关心域名、服务名或 SDK 上下文，不应各自决定日志中的
    /// 源标识；统一在运行时内核边界绑定配置 `id`，保证所有源错误定位一致。
    pub(crate) fn with_source_id(self, source_id: &str) -> Self {
        match self {
            Self::OperationFailed {
                operation,
                kind,
                details,
                ..
            } => Self::OperationFailed {
                source_id: source_id.to_string(),
                operation,
                kind,
                details,
            },
            other => other,
        }
    }

    /// 构造发现源已停机后的拒绝错误。
    pub(crate) fn source_disposed(source_id: impl Into<String>) -> Self {
        Self::OperationFailed {
            source_id: source_id.into(),
            operation: "访问发现源".to_string(),
            kind: DiscoveryErrorKind::Unavailable,
            details: "发现源已 dispose，拒绝后续操作".to_string(),
        }
    }

    /// 构造超时错误。
    pub(crate) fn timeout(
        source_id: impl Into<String>,
        operation: impl Into<String>,
        details: impl Into<String>,
    ) -> Self {
        Self::OperationFailed {
            source_id: source_id.into(),
            operation: operation.into(),
            kind: DiscoveryErrorKind::Timeout,
            details: details.into(),
        }
    }

    /// 构造远端不可用错误。
    pub(crate) fn unavailable(
        source_id: impl Into<String>,
        operation: impl Into<String>,
        details: impl Into<String>,
    ) -> Self {
        Self::OperationFailed {
            source_id: source_id.into(),
            operation: operation.into(),
            kind: DiscoveryErrorKind::Unavailable,
            details: details.into(),
        }
    }
}

/// 服务发现统一结果类型。
pub type DiscoveryResult<T> = Result<T, DiscoveryError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_error_carries_typed_kind() {
        let error = DiscoveryError::timeout("n1", "拉取实例", "5s 超时");
        match error {
            DiscoveryError::OperationFailed {
                source_id,
                operation,
                kind,
                details,
            } => {
                assert_eq!(source_id, "n1");
                assert_eq!(operation, "拉取实例");
                assert_eq!(kind, DiscoveryErrorKind::Timeout);
                assert!(details.contains("5s"));
            }
            other => panic!("错误变体不符合预期: {other:?}"),
        }
    }

    #[test]
    fn with_source_id_preserves_error_kind() {
        let error = DiscoveryError::unavailable("wrong", "订阅服务", "SDK 不可用")
            .with_source_id("nacos-1");
        match error {
            DiscoveryError::OperationFailed {
                source_id, kind, ..
            } => {
                assert_eq!(source_id, "nacos-1");
                assert_eq!(kind, DiscoveryErrorKind::Unavailable);
            }
            other => panic!("错误变体不符合预期: {other:?}"),
        }
    }
}
