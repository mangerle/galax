pub mod diff;
pub mod error;
pub mod traits;

#[cfg(test)]
mod tests;

pub use diff::*;
pub use error::StoreError;
pub use traits::*;

use anyhow::Result;
use galax_common::{ConfigValidationError, DynamicConfig};

/// 将纯配置校验错误映射为存储领域错误，保持控制台 HTTP 状态码契约稳定。
pub fn map_validation_error(error: anyhow::Error) -> anyhow::Error {
    match error.downcast_ref::<ConfigValidationError>() {
        Some(validation) => StoreError::Validation(validation.message().to_string()).into(),
        None => error,
    }
}

/// 在持久化边界执行动态配置语义校验，并统一映射为 [`StoreError::Validation`]。
pub fn validate_dynamic_config(config: &DynamicConfig) -> Result<()> {
    config.validate().map_err(map_validation_error)
}
