use serde::{Deserialize, Serialize};

/// TCP 保活探测机制配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TcpKeepaliveConfig {
    /// 上游 TCP Keepalive 空闲探测时间（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<u64>,
    /// 上游 TCP Keepalive 探测间隔（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    /// 上游 TCP Keepalive 最大探测失败次数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

/// 超时与连接池保活配置。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TimeoutConfig {
    /// 建立 TCP 连接超时（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect: Option<u64>,
    /// 读响应超时（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<u64>,
    /// 写上游超时（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write: Option<u64>,
    /// 空闲连接池清理超时（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<u64>,
    /// 上游 TCP Keepalive 保活检测配置
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_keepalive: Option<TcpKeepaliveConfig>,
}
