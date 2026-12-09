pub mod diff;
pub mod error;
pub mod traits;

#[cfg(test)]
mod tests;

pub use diff::*;
pub use error::{ConfigStoreResult, StoreError};
pub use traits::*;

use galax_common::{ConfigValidationError, DynamicConfig};

/// 将纯配置校验错误映射为存储领域错误，保持控制台 HTTP 状态码契约稳定。
pub fn map_validation_error(error: anyhow::Error) -> StoreError {
    match error.downcast_ref::<ConfigValidationError>() {
        Some(validation) => StoreError::Validation(validation.message().to_string()),
        None => StoreError::from_anyhow("配置校验", error),
    }
}

/// 在持久化边界规范化并校验动态配置。
///
/// 发现源缺失 ID 时先生成稳定兜底 ID，再执行全量语义校验；所有后端写路径共用
/// 该入口，避免控制台新增发现源后因 ID 缺失而出现后端行为分叉。
pub fn validate_dynamic_config(config: &mut DynamicConfig) -> ConfigStoreResult<()> {
    for source in &mut config.discovery_sources {
        source.ensure_id();
    }
    config.validate().map_err(map_validation_error)
}
