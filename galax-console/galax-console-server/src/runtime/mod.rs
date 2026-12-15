//! 控制台运行时只读视图抽象。
//!
//! 嵌入式模式使用 [`LocalRuntimeView`] 直接读取本进程网关运行时；
//! 独立部署模式使用 [`RemoteRuntimeView`] 按节点注册表查询在线网关节点的
//! 只读运行态接口，二者对上层应用服务提供完全一致的数据契约。

use std::collections::HashSet;

use async_trait::async_trait;

use crate::models::{McpRuntimeStatus, ServiceNameItem, ServiceSummary, SystemMetrics};
use crate::service::SystemInfo;

pub mod paths {
    /// 节点内部运行态接口统一前缀。
    pub const PREFIX: &str = "/internal/runtime/";
    /// 系统信息快照。
    pub const SYSTEM_INFO: &str = "/internal/runtime/system-info";
    /// 运行指标快照。
    pub const METRICS: &str = "/internal/runtime/metrics";
    /// 服务名称列表。
    pub const SERVICE_NAMES: &str = "/internal/runtime/service-names";
    /// 服务实例与健康摘要。
    pub const SERVICES: &str = "/internal/runtime/services";
    /// 服务发现源生效 ID 列表。
    pub const DISCOVERY_ACTIVE: &str = "/internal/runtime/discovery-active";
    /// MCP 服务运行时状态摘要。
    pub const MCP_RUNTIME: &str = "/internal/runtime/mcp-runtime";
    /// MCP 服务工具明细（查询参数 `id`）。
    pub const MCP_TOOLS: &str = "/internal/runtime/mcp-tools";
    /// 节点内部接口与心跳共用的鉴权请求头。
    pub const NODE_TOKEN_HEADER: &str = "x-galax-node-token";
}

mod aggregate;
mod local;
mod metrics;
mod remote;

pub use local::LocalRuntimeView;
pub(crate) use remote::RemoteRuntimeView;

/// 运行态查询目标选择。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NodeSelector {
    /// 未显式指定节点：选择最近心跳的在线节点。
    #[default]
    Latest,
    /// 精确查询指定节点。
    Node(String),
    /// 聚合全部在线节点。
    Cluster,
}

impl NodeSelector {
    /// 从 HTTP 查询参数 `node_id` 解析目标：缺省/`auto` 为最近节点，`cluster` 为集群聚合。
    pub fn parse(node_id: Option<&str>) -> Self {
        match node_id.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("auto") => Self::Latest,
            Some("cluster") => Self::Cluster,
            Some(id) => Self::Node(id.to_string()),
        }
    }
}

/// 控制台运行时只读查询抽象。
#[async_trait]
pub trait RuntimeView: Send + Sync {
    async fn system_info(&self, selector: &NodeSelector) -> anyhow::Result<SystemInfo>;
    async fn metrics(&self, selector: &NodeSelector) -> anyhow::Result<SystemMetrics>;
    async fn service_names(&self, selector: &NodeSelector) -> anyhow::Result<Vec<ServiceNameItem>>;
    async fn services(
        &self,
        selector: &NodeSelector,
        keyword: Option<&str>,
        force_refresh: bool,
    ) -> anyhow::Result<Vec<ServiceSummary>>;
    async fn discovery_active_ids(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<HashSet<String>>;
    async fn mcp_runtime_statuses(
        &self,
        selector: &NodeSelector,
    ) -> anyhow::Result<Vec<McpRuntimeStatus>>;
    async fn mcp_tools(
        &self,
        selector: &NodeSelector,
        service_id: &str,
    ) -> anyhow::Result<serde_json::Value>;
}

/// 通过 UDP connect 路由选择推导本机到目标地址的出站网卡 IP（不发送数据包）。
fn local_ip_for_peer(peer: std::net::SocketAddr) -> Option<std::net::IpAddr> {
    use std::net::UdpSocket;
    let bind_addr = if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind_addr).ok()?;
    socket.connect(peer).ok()?;
    socket.local_addr().ok().map(|local| local.ip())
}

/// 推导到指定 IP 地址的本机出站网卡 IP。
pub(crate) fn detect_local_ip_for_ip(ip: std::net::IpAddr, port: u16) -> Option<std::net::IpAddr> {
    local_ip_for_peer(std::net::SocketAddr::new(ip, port))
}

/// 解析 URL 并异步解析主机名，推导本机到目标地址的出站网卡 IP。
///
/// 使用异步 DNS 解析避免在 Tokio 工作线程上执行阻塞 DNS 查询。
pub async fn detect_local_ip_for_url(url: &str) -> Option<std::net::IpAddr> {
    use std::net::{IpAddr, SocketAddr};
    let parsed = url::Url::parse(url).ok()?;
    let port = parsed.port_or_known_default()?;
    let candidates: Vec<SocketAddr> = match parsed.host()? {
        url::Host::Ipv4(ip) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        url::Host::Ipv6(ip) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        url::Host::Domain(domain) => tokio::net::lookup_host((domain, port))
            .await
            .ok()?
            .collect(),
    };
    candidates.into_iter().find_map(local_ip_for_peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[tokio::test]
    async fn detect_local_ip_for_loopback_url_returns_loopback() {
        let ip = detect_local_ip_for_url("http://127.0.0.1:9001")
            .await
            .expect("loopback 路由应可推导");
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    #[tokio::test]
    async fn detect_local_ip_rejects_invalid_url() {
        assert!(detect_local_ip_for_url("not-a-url").await.is_none());
    }
}
