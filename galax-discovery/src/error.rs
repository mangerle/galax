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
}

/// 服务发现统一结果类型。
pub type DiscoveryResult<T> = Result<T, DiscoveryError>;
