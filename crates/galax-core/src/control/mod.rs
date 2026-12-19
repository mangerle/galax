//! Galax 控制面运行时。
//!
//! 负责配置仓库事件、服务发现同步、健康检查、MCP 刷新与启动配置热更新的
//! 统一生命周期协调；数据面代理只消费原子运行时快照。

mod config_runtime;
mod control_plane;
mod dynamic_route;
mod health_check;
pub(crate) mod health_probe;
pub(crate) mod mcp;

pub use control_plane::{
    ControlPlaneConfig, ControlPlaneService, LogLevelUpdater, ManagedBackgroundTask,
};
