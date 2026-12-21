use crate::runtime::PluginBuildContext;
use crate::traits::{GatewayPlugin, PluginCreator, PluginError, PluginResult};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;

/// 插件注册表，管理所有已注册的插件创建器。
///
/// 插件集由**编译期 inventory 收集**决定(各插件文件中的 `inventory::submit!`
/// 在构建时自动汇聚),`new()` 时一次性装入,运行期不支持增删注册。
pub struct PluginRegistry {
    // 直接使用插件静态名称 &'static str 作键，避免启动注册时的堆 String 分配
    creators: HashMap<&'static str, &'static dyn PluginCreator>,
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginRegistry {
    /// 统一注册所有已知的插件创建器。
    pub fn new() -> Self {
        let mut reg = Self {
            creators: HashMap::new(),
        };

        // 自动迭代所有通过 inventory::submit! 提交过来的插件统一描述符
        for descriptor in inventory::iter::<crate::meta::PluginDescriptor> {
            reg.register(descriptor.creator);
        }

        reg
    }

    /// 注册一个插件创建器。
    ///
    /// 仅 [`PluginRegistry::new`] 内部使用:插件集由编译期 inventory 决定,
    /// 运行期注册是死 API,故不对外暴露。
    fn register(&mut self, creator: &'static dyn PluginCreator) {
        let name = creator.plugin_name();
        if self.creators.insert(name, creator).is_some() {
            log::warn!(
                "插件创建器 [name={}] 存在同名重复注册，旧创建器已被覆盖",
                name
            );
        }
    }

    /// 根据结构化的 PluginDefinition 配置，动态多态创建插件实例。
    ///
    /// 返回 `Result` 而非 `Option`:调用方必须显式决定「构建失败是跳过
    /// (fail-open)还是整体失败(fail-closed)」。网关数据面采用 fail-closed——
    /// 安全插件(鉴权/限流)构建失败时宁可保留旧状态,也不能静默剔除后放行。
    pub fn create(
        &self,
        def: &galax_model::PluginDefinition,
    ) -> PluginResult<Arc<dyn GatewayPlugin>> {
        self.create_with_context(def, &PluginBuildContext::default())
    }

    /// 使用显式构建上下文创建插件，并将运行期依赖注入实例。
    pub fn create_with_context(
        &self,
        def: &galax_model::PluginDefinition,
        context: &PluginBuildContext,
    ) -> PluginResult<Arc<dyn GatewayPlugin>> {
        let name = &def.name;
        let args = def.args.as_ref();

        let creator = self.creators.get(name.as_str()).copied().ok_or_else(|| {
            PluginError::UnknownPlugin {
                plugin: name.clone(),
            }
        })?;
        creator
            .create(args, context)
            .map_err(|error| error.with_plugin(name))
    }

    /// 校验插件配置能否成功构建,返回可读错误(未知插件名/配置解析失败)。
    ///
    /// 供控制台在保存前预检:把「保存成功但运行期构建失败静默跳过」的隐蔽失败
    /// 提前为「保存即报错」,用户当场看到缺失字段等具体原因。
    pub fn validate(&self, def: &galax_model::PluginDefinition) -> PluginResult<()> {
        let name = &def.name;
        let creator = self.creators.get(name.as_str()).copied().ok_or_else(|| {
            PluginError::UnknownPlugin {
                plugin: name.clone(),
            }
        })?;
        creator
            .validate(def.args.as_ref())
            .map_err(|error| error.with_plugin(name))
    }
}

/// 全局的惰性初始化插件注册表单例。
static REGISTRY: OnceLock<PluginRegistry> = OnceLock::new();

/// 获取全局注册表引用(crate 内使用)。
///
/// 插件集由编译期 inventory 决定,不对外暴露注册能力;仅
/// [`create_plugin`] / [`validate_plugin`] 两个入口对外。
pub(crate) fn registry() -> &'static PluginRegistry {
    REGISTRY.get_or_init(PluginRegistry::new)
}

/// 内置插件工厂统一入口，按配置动态创建已编译进网关二进制内的内置插件实例。
///
/// 本入口不支持运行期加载外部插件；`GatewayPlugin` 属于内置插件内部契约，不是稳定第三方 SPI。
pub fn create_plugin(def: &galax_model::PluginDefinition) -> PluginResult<Arc<dyn GatewayPlugin>> {
    registry().create(def)
}

/// 使用显式构建上下文创建插件实例。
pub fn create_plugin_with_context(
    def: &galax_model::PluginDefinition,
    context: &PluginBuildContext,
) -> PluginResult<Arc<dyn GatewayPlugin>> {
    registry().create_with_context(def, context)
}

/// 插件配置保存前预检入口(见 [`PluginRegistry::validate`])。
pub fn validate_plugin(def: &galax_model::PluginDefinition) -> PluginResult<()> {
    registry().validate(def)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::{GatewayPlugin, PluginCreator, PluginPhases};
    use galax_model::PluginDefinition;
    use std::sync::Arc;

    /// 始终放行的最小插件,供工厂测试复用(仅实现 name,其余走 trait 默认实现)。
    struct DummyPlugin(&'static str);

    impl GatewayPlugin for DummyPlugin {
        fn name(&self) -> &'static str {
            self.0
        }

        fn phases(&self) -> PluginPhases {
            PluginPhases::EMPTY
        }
    }

    /// 正常创建器:生产 DummyPlugin。
    struct DummyCreator;
    impl PluginCreator for DummyCreator {
        fn plugin_name(&self) -> &'static str {
            "Dummy"
        }
        fn create(
            &self,
            _args: Option<&serde_json::Value>,
            _context: &PluginBuildContext,
        ) -> PluginResult<Arc<dyn GatewayPlugin>> {
            Ok(Arc::new(DummyPlugin("Dummy")) as Arc<dyn GatewayPlugin>)
        }
    }

    /// 总是失败的创建器,用于验证错误传播为 None。
    struct FailingCreator;
    impl PluginCreator for FailingCreator {
        fn plugin_name(&self) -> &'static str {
            "Failing"
        }
        fn create(
            &self,
            _args: Option<&serde_json::Value>,
            _context: &PluginBuildContext,
        ) -> PluginResult<Arc<dyn GatewayPlugin>> {
            Err(PluginError::construction("Failing", "故意失败"))
        }
    }

    static DUMMY_CREATOR: DummyCreator = DummyCreator;
    static FAILING_CREATOR: FailingCreator = FailingCreator;

    fn def(name: &str) -> PluginDefinition {
        PluginDefinition {
            name: name.to_string(),
            args: None,
            order: 0,
        }
    }

    #[test]
    fn create_returns_error_for_unregistered_plugin() {
        let reg = PluginRegistry::new();
        // Arc<dyn GatewayPlugin> 无 Debug,不能用 unwrap_err
        let err = match reg.create(&def("NonExistentPlugin")) {
            Err(e) => e,
            Ok(_) => panic!("未知插件应构建失败"),
        };
        assert!(matches!(
            err,
            PluginError::UnknownPlugin { plugin } if plugin == "NonExistentPlugin"
        ));
    }

    #[test]
    fn register_then_create_returns_plugin() {
        let mut reg = PluginRegistry::new();
        reg.register(&DUMMY_CREATOR);
        let plugin = reg.create(&def("Dummy")).expect("已注册应创建成功");
        assert_eq!(plugin.name(), "Dummy");
    }

    #[test]
    fn create_returns_error_when_creator_fails() {
        let mut reg = PluginRegistry::new();
        reg.register(&FAILING_CREATOR);
        let err = match reg.create(&def("Failing")) {
            Err(e) => e,
            Ok(_) => panic!("创建器失败应返回 Err"),
        };
        assert!(
            format!("{err:?}").contains("故意失败"),
            "期望返回创建失败的具体原因,实际: {err:?}"
        );
    }

    #[test]
    fn register_overwrites_same_name() {
        let mut reg = PluginRegistry::new();
        reg.register(&DUMMY_CREATOR);
        // 同名重复注册视为覆盖,仍能正常创建
        reg.register(&DUMMY_CREATOR);
        assert!(reg.create(&def("Dummy")).is_ok());
    }

    #[test]
    fn create_plugin_uses_global_registry() {
        // create_plugin 走全局单例;未注册名返回错误,不 panic
        assert!(create_plugin(&def("NonExistentPlugin")).is_err());
    }

    #[test]
    fn validate_rejects_unknown_plugin() {
        let reg = PluginRegistry::new();
        let err = reg.validate(&def("NonExistentPlugin")).unwrap_err();
        assert!(matches!(
            err,
            PluginError::UnknownPlugin { plugin } if plugin == "NonExistentPlugin"
        ));
    }

    #[test]
    fn validate_rejects_broken_config_with_concrete_error() {
        let mut reg = PluginRegistry::new();
        reg.register(&FAILING_CREATOR);
        let err = reg.validate(&def("Failing")).unwrap_err();
        assert!(
            format!("{err:?}").contains("故意失败"),
            "期望返回配置解析的具体错误,实际: {err:?}"
        );
    }

    #[test]
    fn validate_accepts_valid_config() {
        let mut reg = PluginRegistry::new();
        reg.register(&DUMMY_CREATOR);
        assert!(reg.validate(&def("Dummy")).is_ok());
    }

    #[test]
    fn test_create_plugin_with_none_or_null_args_for_default_config() {
        // 验证 ResponseCache 在 args 为 None 或 Some(Value::Null) 时能使用默认配置成功实例化
        let def_none = PluginDefinition {
            name: "ResponseCache".to_string(),
            args: None,
            order: 0,
        };
        let plugin_none = create_plugin(&def_none).expect("ResponseCache 缺省 args 应成功创建");
        assert_eq!(plugin_none.name(), "ResponseCache");

        let def_null = PluginDefinition {
            name: "ResponseCache".to_string(),
            args: Some(serde_json::Value::Null),
            order: 0,
        };
        let plugin_null = create_plugin(&def_null).expect("ResponseCache args=null 应成功创建");
        assert_eq!(plugin_null.name(), "ResponseCache");
    }

    #[test]
    fn test_create_plugin_with_none_args_for_required_config_gives_clear_error() {
        // 验证 ApiKey 缺少必填参数时给出清晰的 missing field 错误，而非 invalid type: null
        let def_none = PluginDefinition {
            name: "ApiKey".to_string(),
            args: None,
            order: 0,
        };
        let err = match create_plugin(&def_none) {
            Err(e) => e,
            Ok(_) => panic!("缺少必填字段应构建失败"),
        };
        let err_msg = format!("{err:?}");
        assert!(
            err_msg.contains("missing field"),
            "期望提示 missing field, 实际: {err_msg}"
        );
    }

    #[test]
    fn validate_rejects_mock_invalid_headers_via_schema_registry() {
        let def = PluginDefinition {
            name: "Mock".to_string(),
            args: Some(serde_json::json!({
                "status": 200,
                "body": "ok",
                "headers": {"bad header": "v"}
            })),
            order: 0,
        };
        let err = validate_plugin(&def).unwrap_err();
        assert!(
            matches!(err, PluginError::ConfigValidationFailed { .. }),
            "工厂预检必须复用 schema 校验并归入配置校验失败类别，实际: {err:?}"
        );
        let build_err = match create_plugin(&def) {
            Err(error) => error,
            Ok(_) => panic!("非法 Mock 响应头应导致插件创建失败"),
        };
        assert!(
            matches!(build_err, PluginError::ConstructionFailed { .. }),
            "实例化期配置失败应归入插件创建失败类别，实际: {build_err:?}"
        );
    }

    #[test]
    fn create_reports_config_parse_failure_category() {
        let def = PluginDefinition {
            name: "ApiKey".to_string(),
            args: Some(serde_json::json!({
                "keys": "not-an-array"
            })),
            order: 0,
        };
        let err = match create_plugin(&def) {
            Err(error) => error,
            Ok(_) => panic!("非法 ApiKey 配置应导致配置解析失败"),
        };
        assert!(
            matches!(err, PluginError::ConfigParseFailed { .. }),
            "配置反序列化失败应归入配置解析失败类别，实际: {err:?}"
        );
    }

    #[test]
    fn test_validate_adaptive_concurrency_without_tokio_runtime() {
        let def = PluginDefinition {
            name: "AdaptiveConcurrency".to_string(),
            args: Some(serde_json::json!({
                "min_concurrency": 5,
                "max_concurrency": 100,
                "cpu_threshold": 85.0
            })),
            order: 0,
        };
        validate_plugin(&def).expect("非 Tokio 线程校验 AdaptiveConcurrency 不得 panic");
    }
}
