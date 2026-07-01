use serde::{Deserialize, Serialize};
use crate::predicates::Predicate;

/// 过滤器配置定义，代表网关过滤器的结构化参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterDefinition {
    /// 过滤器插件名称，例如 "StripPrefix"
    pub name: String,
    /// 过滤器参数，例如 "1"
    pub args: Option<String>,
    /// 优先级，数值越小越先执行。
    /// 全局过滤器可以默认为 -100，路由过滤器默认为 0。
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
    /// 结构化过滤器配置列表
    #[serde(default)]
    pub filters: Vec<FilterDefinition>,
}

/// 运行时路由实体。
#[derive(Debug, Clone)]
pub struct Route {
    pub id: String,
    pub uri: String,
    pub predicates: Vec<Predicate>,
    pub filters: Vec<FilterDefinition>,
}

impl From<RouteDefinition> for Route {
    fn from(def: RouteDefinition) -> Self {
        Route {
            id: def.id,
            uri: def.uri,
            predicates: def.predicates,
            filters: def.filters,
        }
    }
}
