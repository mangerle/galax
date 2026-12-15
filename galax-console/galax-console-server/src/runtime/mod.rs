//! 控制台运行时只读视图与节点内部运行态契约。
//!
//! 共享 DTO 与 [`RuntimeView`] 抽象位于 `galax-console-contracts`，本地视图位于
//! `galax-node-runtime`；本模块仅保留独立控制台使用的远程节点聚合视图。

mod aggregate;
mod remote;

pub use galax_console_contracts::{NodeSelector, RuntimeView, paths};
pub(crate) use remote::RemoteRuntimeView;
