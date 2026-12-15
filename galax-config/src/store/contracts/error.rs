use thiserror::Error;

/// 动态配置存储领域错误枚举。
///
/// 由配置校验与控制面写入路径统一返回，供上层（如控制台 HTTP 接口）基于类型匹配
/// 精确映射为对应的状态码，替代各业务模块各自维护的临时标记结构体。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum StoreError {
    /// 客户端输入或实体语义校验失败（对应 HTTP 400 Bad Request）
    #[error("配置校验失败: {0}")]
    Validation(String),
    /// 目标配置实体不存在（对应 HTTP 404 Not Found）
    #[error("目标配置不存在: {0}")]
    NotFound(String),
    /// 资源唯一性或引用约束冲突（对应 HTTP 409 Conflict）
    #[error("配置资源冲突: {0}")]
    Conflict(String),
    /// 存储后端操作超时（对应 HTTP 504 Gateway Timeout）
    #[error("配置存储操作超时，操作: {operation}，超时上限: {timeout_ms}ms")]
    Timeout { operation: String, timeout_ms: u64 },
    /// 底层存储后端故障（对应 HTTP 500 Internal Server Error）
    #[error("配置存储后端异常: {0}")]
    Backend(String),
}

impl StoreError {
    /// 将内部 `anyhow` 错误收敛为配置存储领域错误；已有 [`StoreError`] 保持不变。
    pub fn from_anyhow(operation: impl AsRef<str>, error: anyhow::Error) -> Self {
        match error.downcast::<Self>() {
            Ok(store_error) => store_error,
            Err(error) => Self::Backend(format!("{}: {error:#}", operation.as_ref())),
        }
    }

    /// 为错误详情补充操作上下文并保留原错误变体。
    ///
    /// 供边界层附加文件路径等定位信息，避免用字符串化覆盖原始 [`StoreError`] 变体。
    pub fn with_context(self, context: impl AsRef<str>) -> Self {
        let context = context.as_ref();
        match self {
            Self::Validation(detail) => Self::Validation(format!("{context}: {detail}")),
            Self::NotFound(detail) => Self::NotFound(format!("{context}: {detail}")),
            Self::Conflict(detail) => Self::Conflict(format!("{context}: {detail}")),
            Self::Backend(detail) => Self::Backend(format!("{context}: {detail}")),
            Self::Timeout { .. } => self,
        }
    }
}

/// 配置仓库统一结果类型。
pub type ConfigStoreResult<T> = Result<T, StoreError>;
