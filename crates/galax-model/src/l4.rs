//! 原生 L4 TCP / TLS SNI 透传代理配置模型。

use serde::{Deserialize, Serialize};

/// L4 传输层代理协议模式。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum L4Protocol {
    /// 纯 TCP 字节流透传（按端口直连转发，如 MySQL / PostgreSQL / Redis / SSH）。
    #[default]
    Tcp,
    /// TLS SNI 透传（不终结 TLS，仅窥探 ClientHello SNI 域名后原样转发密文流）。
    TlsPassthrough,
}

/// PROXY protocol 版本选择。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProxyProtocolVersion {
    /// HAProxy PROXY protocol v1（ASCII 文本格式）。
    V1,
    /// HAProxy PROXY protocol v2（二进制格式，生产推荐）。
    V2,
}

/// 单条 L4 路由规则（静态监听端口在启动配置声明，端口内路由与后端走热更新快照）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct L4RouteDefinition {
    /// 路由唯一标识。
    pub id: String,
    /// 绑定的本地 L4 监听端口（须在 `gateway.yaml` 的 `l4_listeners` 中声明）。
    pub listen_port: u16,
    /// 协议模式：`tcp` 或 `tls_passthrough`。
    #[serde(default)]
    pub protocol: L4Protocol,
    /// `tls_passthrough` 模式下的 SNI 域名列表（支持精确与通配符 `*.example.com`；为空表示该端口默认兜底路由）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sni_hosts: Vec<String>,
    /// 上游目标：支持 `lb://<service>`（走 `galax-lb` 负载均衡与健康检查）或直连 `host:port`。
    pub upstream: String,
    /// 双向透传空闲超时秒数（缺省 300 秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// 向上游发送 PROXY protocol 头部透传真实客户端地址（缺省不发送）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_proxy_protocol: Option<ProxyProtocolVersion>,
}
