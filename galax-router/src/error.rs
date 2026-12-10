use std::error::Error;

use thiserror::Error;

/// 路由注册表编译错误。
#[derive(Debug, Error)]
pub enum RouteRegistryError {
    /// 路由缺少路径断言，无法进入匹配索引。
    #[error("路由 [{route_id}] 未配置 path 断言，至少需要指定一条路径模式")]
    MissingPath { route_id: String },
    /// 路由匹配结构已构建，但调用方提供的运行时载荷编译失败。
    #[error("路由 [{route_id}] 的运行时载荷构建失败: {source}")]
    PayloadBuild {
        route_id: String,
        #[source]
        source: Box<dyn Error + Send + Sync + 'static>,
    },
}
