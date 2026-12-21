//! galax-router 是网关项目的路由与断言核心模块。
//! 它定义了路由定义、运行时路由、断言类型，并利用 `matchit` 实现了高性能的路由匹配。

mod error;
mod host;
mod registry;
mod route;

pub use error::RouteRegistryError;
pub use registry::{EmptyHeaders, HeaderLookup, RouteEntry, RouteMatch, RouteRegistry};
pub use route::Route;
