use thiserror::Error;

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
    #[error("服务发现源 [{source_id}] 执行 {operation} 失败: {details}")]
    OperationFailed {
        source_id: String,
        operation: String,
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
            details: format!("{error:#}"),
        }
    }

    /// 将单个源操作错误归属到配置源 ID，保留操作与详情。
    ///
    /// 协议后端通常只关心域名、服务名或 SDK 上下文，不应各自决定日志中的
    /// 源标识；统一在运行时内核边界绑定配置 `id`，保证所有源错误定位一致。
    pub(crate) fn with_source_id(self, source_id: &str) -> Self {
        match self {
            Self::OperationFailed {
                operation, details, ..
            } => Self::OperationFailed {
                source_id: source_id.to_string(),
                operation,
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
            details: "发现源已 dispose，拒绝后续操作".to_string(),
        }
    }
}

/// 服务发现统一结果类型。
pub type DiscoveryResult<T> = Result<T, DiscoveryError>;
