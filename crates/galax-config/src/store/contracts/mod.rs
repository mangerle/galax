pub mod backoff;
pub mod codec;
pub mod diff;
pub mod error;
pub mod helpers;
pub mod traits;

#[cfg(test)]
mod tests;

pub use backoff::{Jitter, RetryBackoff};
pub(crate) use codec::content_fingerprint;
pub use codec::{
    decode_json_snapshot, decode_json_snapshot_blocking, parse_dynamic_config_blocking,
    serialize_json_config, serialize_yaml_config, validate_and_serialize_json_blocking,
    validate_and_serialize_yaml_blocking,
};
pub(crate) use codec::{deserialize_dynamic_config_blocking, deserialize_json_snapshot_blocking};
pub use diff::*;
pub use error::{ConfigStoreResult, StoreError};
pub use helpers::with_timeout;
pub use traits::*;

use galax_model::{ConfigValidationError, DynamicConfig};

use crate::dynamic::normalize_dynamic_config_ids;

/// 将纯配置校验错误映射为存储领域错误，保持控制台 HTTP 状态码契约稳定。
pub fn map_validation_error(error: ConfigValidationError) -> StoreError {
    StoreError::Validation(error.message().to_string())
}

/// 在持久化边界规范化并校验动态配置。
///
/// 发现源缺失 ID 时先生成稳定兜底 ID，再执行全量语义校验；所有后端写路径共用
/// 该入口，避免控制台新增发现源后因 ID 缺失而出现后端行为分叉。
pub fn validate_dynamic_config(config: &mut DynamicConfig) -> ConfigStoreResult<()> {
    normalize_dynamic_config_ids(config);
    config.validate().map_err(map_validation_error)
}
