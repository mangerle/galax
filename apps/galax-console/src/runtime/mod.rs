//! 管理端节点运行态查询客户端与集群聚合。
//!
//! 运行态观测由网关 observability 端口的 HTTP 接口提供；管理端只作为 HTTP 客户端
//! 查询节点并在集群维度做数据聚合，不再定义跨端 `RuntimeView` trait 抽象。

mod aggregate;
mod client;

pub(crate) use client::NodeRuntimeClient;

/// 运行态查询的节点可用性错误（用于 HTTP 层映射 404/503 而非笼统 500）。
#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum RuntimeNodeError {
    #[error("当前没有在线的网关节点可查询")]
    NoOnlineNode,
    #[error("节点 [{0}] 不存在")]
    NodeNotFound(String),
    #[error("节点 [{0}] 当前离线")]
    NodeOffline(String),
}
pub use galax_common::{NodeSelector, paths};
