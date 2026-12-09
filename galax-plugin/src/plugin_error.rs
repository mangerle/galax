use thiserror::Error;

/// 插件领域错误。
///
/// 公开 API 只暴露本类型，插件内部仍可使用 `anyhow` 组织实现细节；在边界处通过
/// [`PluginError::from_anyhow`] 补充插件名和操作阶段，避免调用方依赖宽泛错误类型。
#[derive(Debug, Error)]
pub enum PluginError {
    /// 配置引用了未注册的插件。
    #[error("未知插件 [name={plugin}],请检查插件名拼写")]
    UnknownPlugin { plugin: String },

    /// 插件创建、校验或执行失败。
    #[error("插件 [{plugin}] {operation} 失败: {details}")]
    OperationFailed {
        plugin: String,
        operation: String,
        details: String,
    },
}

impl PluginError {
    /// 补充发生错误的插件名。
    pub(crate) fn with_plugin(mut self, plugin: impl Into<String>) -> Self {
        match &mut self {
            Self::UnknownPlugin {
                plugin: current, ..
            }
            | Self::OperationFailed {
                plugin: current, ..
            } => *current = plugin.into(),
        }
        self
    }

    /// 补充插件错误发生的操作阶段。
    pub(crate) fn with_operation(mut self, operation: impl Into<String>) -> Self {
        if let Self::OperationFailed {
            operation: current, ..
        } = &mut self
        {
            *current = operation.into();
        }
        self
    }

    /// 使用插件名、操作阶段和底层错误构造领域错误。
    pub fn from_anyhow(
        plugin: impl Into<String>,
        operation: impl Into<String>,
        error: anyhow::Error,
    ) -> Self {
        Self::OperationFailed {
            plugin: plugin.into(),
            operation: operation.into(),
            details: format!("{error:#}"),
        }
    }
}

impl From<anyhow::Error> for PluginError {
    fn from(error: anyhow::Error) -> Self {
        Self::from_anyhow("未知插件", "执行", error)
    }
}

macro_rules! impl_plugin_error_from {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl From<$ty> for PluginError {
                fn from(error: $ty) -> Self {
                    Self::from_anyhow("未知插件", "执行", anyhow::Error::new(error))
                }
            }
        )+
    };
}

impl_plugin_error_from!(
    serde_json::Error,
    http::Error,
    http::header::InvalidHeaderName,
    http::header::InvalidHeaderValue,
    std::io::Error,
    regex::Error,
    reqwest::Error,
    jsonwebtoken::errors::Error,
    url::ParseError,
    uuid::Error,
    tokio::task::JoinError,
    Box<pingora::Error>,
);

/// 插件统一结果类型。
pub type PluginResult<T> = Result<T, PluginError>;
