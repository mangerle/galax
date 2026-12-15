//! 管理端节点运行态查询客户端与集群聚合。
//!
//! 运行态观测由网关 observability 端口的 HTTP 接口提供；管理端只作为 HTTP 客户端
//! 查询节点并在集群维度做数据聚合，不再定义跨端 `RuntimeView` trait 抽象。

mod aggregate;
mod client;

pub(crate) use client::NodeRuntimeClient;
pub use galax_common::{NodeSelector, paths};
