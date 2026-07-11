use crate::predicates::Predicates;
pub use galax_common::{
    PluginDefinition, RouteDefinition, TcpKeepaliveConfig, TimeoutConfig, UpstreamTarget,
};

/// 运行时路由实体。
#[derive(Debug, Clone)]
pub struct Route {
    pub id: String,
    pub uri: String,
    pub predicates: Predicates,
    pub plugins: Vec<PluginDefinition>,
    pub strip_prefix: Option<usize>,
    pub strip_index: Option<usize>,
    pub timeout: Option<TimeoutConfig>,
    pub target: UpstreamTarget,
}

impl From<RouteDefinition> for Route {
    fn from(def: RouteDefinition) -> Self {
        let target = UpstreamTarget::parse(&def.uri);
        // 配置态断言即运行态:正则在反序列化时已由 RegexSpec 预编译,
        // 路由构建无需额外编译阶段,也不可失败。
        Route {
            id: def.id,
            uri: def.uri,
            predicates: def.predicates,
            plugins: def.plugins,
            strip_prefix: def.strip_prefix,
            strip_index: def.strip_index,
            timeout: def.timeout,
            target,
        }
    }
}
