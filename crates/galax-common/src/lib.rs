//! Galax 跨网关与管理端共享的无 Pingora 基础层。
//!
//! 提供日志初始化、访问日志 Query 策略、节点/运行态协议 DTO、系统信息快照构造与
//! 通用网络辅助；不依赖 Pingora、Axum、SQLx 或配置仓库后端实现。

pub mod access_log;
mod auth;
#[cfg(feature = "bounded-cache")]
pub mod bounded_cache;
pub mod config_status;
#[cfg(feature = "k8s-client")]
pub mod k8s;
pub mod logging;
mod metrics;
mod net;
mod node;
pub mod retry;
mod runtime;
pub mod runtime_info;
mod system_info;
pub mod tap;

pub use auth::constant_time_token_eq;
pub use config_status::{
    ActiveStaticSite, ConfigApplyEntityFailure, ConfigApplyEntityKind, ConfigApplyFailure,
    ConfigApplyFailureCategory, ConfigApplyPendingReason, ConfigApplyState, ConfigApplyStatus,
    NodeConfigApplyStatus,
};
pub use metrics::*;
pub use net::{
    OutboundUrlPolicy, detect_local_ip_for_ip, detect_local_ip_for_url,
    is_forbidden_metadata_or_link_local_ip, is_safe_node_report_ip, validate_outbound_url,
};
pub use node::NodeHeartbeat;
pub use retry::{Jitter, RetryBackoff, sleep_or_shutdown};
pub use runtime::{
    McpRuntimeStatus, McpServiceSummary, NodeSelector, ServiceInstanceSummary, ServiceNameItem,
    ServiceSummary, paths,
};
pub use system_info::{PortInfo, SystemInfo};
