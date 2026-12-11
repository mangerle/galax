use thiserror::Error;

/// 动态配置语义校验错误。
///
/// 该类型属于纯数据类型契约，不依赖具体存储后端；配置仓库在持久化边界
/// 将其映射为 [配置仓库的 StoreError::Validation]，控制台据此返回 400。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("配置校验失败: {0}")]
pub struct ConfigValidationError(String);

impl ConfigValidationError {
    /// 使用中文动态上下文构造校验错误。
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    /// 返回不带类型包装的原始校验说明。
    pub fn message(&self) -> &str {
        &self.0
    }
}
