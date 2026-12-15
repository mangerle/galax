//! Galax 跨网关与管理端共享的无 Pingora 基础层。
//!
//! 提供日志初始化、访问日志 Query 策略、节点/运行态协议 DTO、系统信息快照构造与
//! 通用网络辅助；不依赖 Pingora、Axum、SQLx 或配置仓库后端实现。

pub mod access_log;
pub mod logging;
mod metrics;
mod net;
mod node;
mod plugin;
mod runtime;
pub mod runtime_info;
mod system_info;

pub use metrics::*;
pub use net::{detect_local_ip_for_ip, detect_local_ip_for_url};
pub use node::NodeHeartbeat;
pub use plugin::{PluginCatalog, PluginMetaInfo};
pub use runtime::{
    McpRuntimeStatus, McpServiceSummary, NodeSelector, RuntimeView, ServiceInstanceSummary,
    ServiceNameItem, ServiceSummary, paths,
};
pub use system_info::{PortInfo, SystemInfo};
