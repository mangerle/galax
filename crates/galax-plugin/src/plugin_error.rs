use thiserror::Error;

/// 插件领域错误。
///
/// 按失败阶段拆分强类型变体，调用方可直接按配置解析、配置校验、实例构建与执行失败分别处理；
/// 插件内部仍可使用 `anyhow` 组织细节，但跨越插件边界时必须通过对应构造函数补充插件名与阶段上下文，
/// 不再使用占位的“未知插件/执行”文案。
#[derive(Debug, Error)]
pub enum PluginError {
    /// 配置引用了未注册的插件。
    #[error("未知插件 [name={plugin}],请检查插件名拼写")]
    UnknownPlugin { plugin: String },

    /// 插件配置 JSON 反序列化失败。
    #[error("插件 [{plugin}] 解析配置失败: {details}")]
    ConfigParseFailed { plugin: String, details: String },

    /// 插件配置语义校验失败。
    #[error("插件 [{plugin}] 配置校验失败: {details}")]
    ConfigValidationFailed { plugin: String, details: String },

    /// 插件实例构建失败。
    #[error("插件 [{plugin}] 创建失败: {details}")]
    ConstructionFailed { plugin: String, details: String },

    /// 插件钩子运行期执行失败。
    #[error("插件 [{plugin}] 执行 [{operation}] 失败: {details}")]
    ExecutionFailed {
        plugin: String,
        operation: String,
        details: String,
    },
}

impl PluginError {
    /// 构造配置解析失败错误。
    pub fn config_parse(plugin: impl Into<String>, error: impl std::fmt::Display) -> Self {
        Self::ConfigParseFailed {
            plugin: plugin.into(),
            details: error.to_string(),
        }
    }

    /// 构造配置校验失败错误。
    pub fn validation(plugin: impl Into<String>, error: impl std::fmt::Display) -> Self {
        Self::ConfigValidationFailed {
            plugin: plugin.into(),
            details: error.to_string(),
        }
    }

    /// 构造插件实例创建失败错误。
    pub fn construction(plugin: impl Into<String>, error: impl std::fmt::Display) -> Self {
        Self::ConstructionFailed {
            plugin: plugin.into(),
            details: error.to_string(),
        }
    }

    /// 构造插件执行期失败错误。
    pub fn execution(
        plugin: impl Into<String>,
        operation: impl Into<String>,
        error: impl std::fmt::Display,
    ) -> Self {
        Self::ExecutionFailed {
            plugin: plugin.into(),
            operation: operation.into(),
            details: error.to_string(),
        }
    }

    /// 补充或覆盖发生错误的插件名。
    pub fn with_plugin(mut self, plugin: impl Into<String>) -> Self {
        let plugin = plugin.into();
        match &mut self {
            Self::UnknownPlugin {
                plugin: current, ..
            }
            | Self::ConfigParseFailed {
                plugin: current, ..
            }
            | Self::ConfigValidationFailed {
                plugin: current, ..
            }
            | Self::ConstructionFailed {
                plugin: current, ..
            }
            | Self::ExecutionFailed {
                plugin: current, ..
            } => *current = plugin,
        }
        self
    }
}

/// 插件统一结果类型。
pub type PluginResult<T> = Result<T, PluginError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_categories_are_explicit_and_keep_plugin_context() {
        let parse = PluginError::config_parse("Demo", "缺少字段 name").with_plugin("Actual");
        assert!(matches!(parse, PluginError::ConfigParseFailed { .. }));
        assert!(format!("{parse}").contains("Actual"));
        assert!(format!("{parse}").contains("缺少字段 name"));

        let validation = PluginError::validation("Demo", "权限值非法");
        assert!(matches!(
            validation,
            PluginError::ConfigValidationFailed { .. }
        ));

        let build = PluginError::construction("Demo", "端口非法");
        assert!(matches!(build, PluginError::ConstructionFailed { .. }));

        let execution = PluginError::execution("Demo", "request_filter", "内部失败");
        assert!(matches!(
            execution,
            PluginError::ExecutionFailed { ref operation, .. } if operation == "request_filter"
        ));
        assert!(format!("{execution}").contains("request_filter"));
    }
}
