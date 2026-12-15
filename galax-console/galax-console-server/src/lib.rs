mod admin;
mod application;
mod handlers;
mod models;
mod router;
pub mod runtime;
mod service;
mod static_files;

pub use galax_console_contracts::{
    McpRuntimeStatus, McpServiceSummary, NodeHeartbeat, NodeSelector, PortInfo, RuntimeView,
    ServiceInstanceSummary, ServiceNameItem, ServiceSummary, SystemInfo, SystemMetrics, paths,
};
pub use service::{
    ConsoleMetrics, ConsoleMode, ConsoleServeConfig, LocalNodeIdentity, StandaloneConsoleConfig,
    run_standalone_console, serve_console,
};
