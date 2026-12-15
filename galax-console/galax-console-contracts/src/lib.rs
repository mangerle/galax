//! 控制台、数据面节点内部接口与管理端共享的数据契约。
//!
//! 本 crate 不依赖任何数据面运行时、Pingora、HTTP 框架或管理端数据库实现，
//! 供轻量网关、独立控制台与嵌入式控制台共同引用。

mod metrics;
mod net;
mod node;
mod plugin;
mod runtime;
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
