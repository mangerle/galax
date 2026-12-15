//! 网关节点本地运行态只读视图。
//!
//! 该 crate 属于数据面节点自身能力：即使关闭控制台特性，节点仍需通过
//! observability 端口的内部接口向独立控制台提供运行态只读快照。

mod local;
mod metrics;
mod process_metrics;

pub use local::LocalRuntimeView;
