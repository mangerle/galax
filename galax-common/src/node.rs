//! 数据面节点向控制台上报的心跳契约。

use serde::{Deserialize, Serialize};

/// 节点心跳上报载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeHeartbeat {
    /// 节点上报的本机可达 IP（必填）
    #[serde(default)]
    pub ip: String,
    /// 节点业务监听端口（HTTP，未启用时用 TLS）
    #[serde(default)]
    pub service_port: u16,
    /// 节点 observability 监听端口
    #[serde(default)]
    pub observability_port: u16,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub metadata: String,
}
