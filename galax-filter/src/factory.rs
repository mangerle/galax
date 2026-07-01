use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use crate::traits::{GatewayFilter, FilterCreator};

/// 过滤器注册表，管理所有已注册的插件创建器。
pub struct FilterRegistry {
    // 采用静态引用的 HashMap，避免任何运行期内存管理开销
    creators: HashMap<String, &'static dyn FilterCreator>,
}

impl Default for FilterRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl FilterRegistry {
    /// 统一注册所有已知的过滤器插件创建器。
    pub fn new() -> Self {
        let mut reg = Self { creators: HashMap::new() };
        
        // 自动迭代所有通过 inventory::submit! 提交过来的插件静态创建器
        for creator in inventory::iter::<&'static dyn FilterCreator> {
            reg.register(*creator);
        }
        
        reg
    }

    /// 注册一个自定义过滤器创建器。
    pub fn register(&mut self, creator: &'static dyn FilterCreator) {
        self.creators.insert(creator.filter_name().to_string(), creator);
    }

    /// 根据结构化的 FilterDefinition 配置，动态多态创建过滤器实例。
    pub fn create(&self, def: &galax_router::FilterDefinition) -> Option<Arc<dyn GatewayFilter>> {
        let name = &def.name;
        let args = def.args.as_deref().unwrap_or("");

        if let Some(creator) = self.creators.get(name) {
            match creator.create(args) {
                Ok(filter) => Some(filter),
                Err(e) => {
                    log::error!("构建过滤器 [{}] 失败: {:?}", name, e);
                    None
                }
            }
        } else {
            log::warn!("未注册的过滤器类型: {}", name);
            None
        }
    }
}

/// 全局的惰性初始化插件注册表单例。
static REGISTRY: OnceLock<FilterRegistry> = OnceLock::new();

/// 获取全局注册表引用的公有函数。允许外部在运行时注册自定义 Creator 插件。
pub fn get_registry() -> &'static FilterRegistry {
    REGISTRY.get_or_init(FilterRegistry::new)
}

/// 过滤器工厂统一入口。外部通过该入口无感实现动态插件创建。
pub fn create_filter(def: &galax_router::FilterDefinition) -> Option<Arc<dyn GatewayFilter>> {
    get_registry().create(def)
}
