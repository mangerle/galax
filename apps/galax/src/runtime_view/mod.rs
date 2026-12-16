//! 网关节点本地运行态只读视图与指标采集。
//!
//! 供 observability 节点内部运行态接口（`/internal/runtime/*`）使用；
//! 仅作为网关自身能力存在，不依赖管理端。

mod local;
mod metrics;
mod process_metrics;

pub use local::LocalRuntimeView;
