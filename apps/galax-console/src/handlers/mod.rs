//! 控制台 API handler 集合,按资源拆分为子模块,统一经此 re-export。
//!
//! `server` 通过 `use crate::handlers::*;` 引用各 handler,故本模块对子模块
//! 公共 handler 做 glob re-export。共享项(错误响应、内置插件元数据等)在 [`common`]。

mod audit;
mod auth;
mod certificate;
pub(crate) mod common;
mod config_status;
mod discovery;
mod domain;
mod grpc_transcode;
mod mcp;
mod metrics;
mod nodes;
mod plugin;
mod route;
mod service;
mod static_site;
mod tap;
mod users;

pub use audit::*;
pub use auth::*;
pub use certificate::*;
pub use config_status::*;
pub use discovery::*;
pub use domain::*;
pub use grpc_transcode::*;
pub use mcp::*;
pub use metrics::*;
pub use nodes::*;
pub use plugin::*;
pub use route::*;
pub use service::*;
pub use static_site::*;
pub use tap::*;
pub use users::*;
