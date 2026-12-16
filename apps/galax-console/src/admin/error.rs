//! 管理端存储领域错误。

use thiserror::Error;

/// 管理端存储错误枚举（与配置中心的 `galax_config::StoreError` 完全独立）。
///
/// # 设计原理（Why）
/// 管理端数据库只承载用户、审计、登录限流与节点注册，不参与配置中心语义；
/// 独立错误类型避免管理端实现被迫依赖配置仓库错误契约，同时保留与 HTTP 状态码
/// 一一对应的语义分类供处理器精确映射。
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum AdminError {
    /// 参数或业务校验失败（对应 HTTP 400）
    #[error("管理端参数校验失败: {0}")]
    Validation(String),
    /// 目标记录不存在（对应 HTTP 404）
    #[error("管理端记录不存在: {0}")]
    NotFound(String),
    /// 唯一性或约束冲突（对应 HTTP 409）
    #[error("管理端资源冲突: {0}")]
    Conflict(String),
    /// 存储操作超时（对应 HTTP 504）
    #[error("管理端存储操作超时，操作: {operation}，超时上限: {timeout_ms}ms")]
    Timeout { operation: String, timeout_ms: u64 },
    /// 底层存储后端异常（对应 HTTP 500）
    #[error("管理端存储后端异常: {0}")]
    Backend(String),
}

impl AdminError {
    /// 将内部 `anyhow` 错误收敛为管理端领域错误；已是 [`AdminError`] 时保持原变体。
    pub(crate) fn from_anyhow(operation: impl AsRef<str>, error: anyhow::Error) -> Self {
        match error.downcast::<Self>() {
            Ok(admin_error) => admin_error,
            Err(error) => Self::Backend(format!("{}: {error:#}", operation.as_ref())),
        }
    }
}

/// 管理端存储统一结果类型。
pub(crate) type AdminResult<T> = Result<T, AdminError>;
