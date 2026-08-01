//! 控制台 API handler 集合,按资源拆分为子模块,统一经此 re-export。
//!
//! `service.rs` 通过 `use crate::handlers::*;` 引用各 handler,故本模块对子模块
//! 公共 handler 做 glob re-export。共享项(错误响应、内置插件元数据等)在 [`common`],
//! `load_config_or_err!` 宏定义在此处供子模块使用。

/// 读取动态配置(经 AppState 短 TTL 快照缓存),失败则记录日志并返回 500 响应。
///
/// 供各资源 handler 在入口处使用:`let config = load_config_or_err!(state);`
/// 展开处引用 [`common::internal_server_error`],故使用本宏的子模块需 `use super::common::*`。
/// 定义须先于各子模块声明(textual scoping:宏对其后声明的子模块可见)。
/// 内部调用 [`AppState::load_config_cached`]:命中 500ms TTL 快照直接返回,
/// 不再每个 API 请求都全量解析配置(File 后端大配置下解析可达秒级阻塞)。
macro_rules! load_config_or_err {
    ($state:expr) => {
        match $state.load_config_cached().await {
            Ok(cfg) => cfg,
            Err(e) => {
                // 错误详情只进日志,不回显(可能包含 DB 驱动错误/文件路径等内部细节)
                log::error!("读取动态配置失败: {:?}", e);
                return internal_server_error("读取动态配置失败");
            }
        }
    };
}

mod auth;
mod certificate;
pub(crate) mod common;
mod discovery;
mod domain;
mod mcp;
mod metrics;
mod plugin;
mod route;
mod service;
mod users;

pub use auth::*;
pub use certificate::*;
pub use common::CurrentUser;
pub use discovery::*;
pub use domain::*;
pub use mcp::*;
pub use metrics::*;
pub use plugin::*;
pub use route::*;
pub use service::*;
pub use users::*;
