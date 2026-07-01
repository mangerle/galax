use serde::{Deserialize, Serialize};
use crate::predicates::Predicate;

/// 插件配置定义，代表网关插件的结构化参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDefinition {
    /// 插件名称，例如 "StripPrefix"
    pub name: String,
    /// 插件参数
    pub args: Option<serde_json::Value>,
    /// 优先级，数值越小越先执行。
    /// 全局插件可以默认为 -100，路由插件默认为 0。
    #[serde(default)]
    pub order: i32,
}

/// 路由定义，对应配置文件中的静态或动态路由配置结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteDefinition {
    /// 路由唯一标识
    pub id: String,
    /// 路由目标 URI，例如 "lb://user-service" 或 "https://api.example.com"
    pub uri: String,
    /// 路由断言列表，所有断言都满足时才匹配该路由
    pub predicates: Vec<Predicate>,
    /// 结构化插件配置列表
    #[serde(default)]
    pub plugins: Vec<PluginDefinition>,
    /// 裁剪前 N 个路径前缀分段
    pub strip_prefix: Option<usize>,
    /// 精确裁剪第 N 个路径前缀分段 (1-indexed)
    pub strip_index: Option<usize>,
}

/// 运行时路由实体。
#[derive(Debug, Clone)]
pub struct Route {
    pub id: String,
    pub uri: String,
    pub predicates: Vec<Predicate>,
    pub plugins: Vec<PluginDefinition>,
    pub strip_prefix: Option<usize>,
    pub strip_index: Option<usize>,
}

impl From<RouteDefinition> for Route {
    fn from(def: RouteDefinition) -> Self {
        Route {
            id: def.id,
            uri: def.uri,
            predicates: def.predicates,
            plugins: def.plugins,
            strip_prefix: def.strip_prefix,
            strip_index: def.strip_index,
        }
    }
}
