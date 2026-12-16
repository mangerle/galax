//! 配置仓库公共异步辅助。

use std::future::Future;
use std::time::Duration;

use super::{ConfigStoreResult, StoreError};

/// 为存储后端异步操作包裹统一超时与错误映射。
///
/// # 设计原理（Why）
/// 超时统一映射为 [`StoreError::Timeout`] 并保留操作名与毫秒上限；内部错误若已是
/// [`StoreError`] 则保留原变体，若为普通 `anyhow` 错误则补充操作上下文并包装为
/// [`StoreError::Backend`]。
///
/// # Errors
/// 操作超时返回 [`StoreError::Timeout`]，内部失败按上述规则返回对应领域错误。
pub async fn with_timeout<T, E, F>(
    operation: impl Into<String>,
    timeout: Duration,
    future: F,
) -> ConfigStoreResult<T>
where
    E: Into<anyhow::Error>,
    F: Future<Output = Result<T, E>>,
{
    let operation = operation.into();
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(StoreError::from_anyhow(&operation, error.into())),
        Err(_) => Err(StoreError::Timeout {
            operation,
            timeout_ms: timeout.as_millis() as u64,
        }),
    }
}
