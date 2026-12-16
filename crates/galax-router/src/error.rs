use std::error::Error;

use thiserror::Error;

/// 路由注册表编译错误。
#[derive(Debug, Error)]
pub enum RouteRegistryError {
    /// 路由缺少路径断言，无法进入匹配索引。
    #[error("路由 [{route_id}] 未配置 path 断言，至少需要指定一条路径模式")]
    MissingPath { route_id: String },
    /// 路由的 method 断言列表为空或包含空白方法名，无法构成有效方法约束。
    #[error("路由 [{route_id}] 的 method 断言配置非法：必须至少包含一个非空 HTTP 方法")]
    InvalidMethod { route_id: String },
    /// 路由路径模式中的裸通配符未作为末尾独立分段出现。
    #[error("路由 [{route_id}] 的路径模式 [{pattern}] 含非末尾通配符，* / ** 仅允许出现在路径末尾")]
    InvalidPathPattern { route_id: String, pattern: String },
    /// 路由匹配结构已构建，但调用方提供的运行时载荷编译失败。
    ///
    /// 载荷类型 `T` 与错误体系由调用方注入，路由层不感知其具体错误枚举；
    /// 为保持两侧编译期解耦，这里以不透明 boxed source 透传，由上层消费方
    /// 通过 `anyhow::Context` 或包级错误转换补齐业务上下文。
    #[error("路由 [{route_id}] 的运行时载荷构建失败: {source}")]
    PayloadBuild {
        route_id: String,
        #[source]
        source: Box<dyn Error + Send + Sync + 'static>,
    },
}
