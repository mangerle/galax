//! 网关网络监听配置模型。

use std::net::{IpAddr, Ipv4Addr};

use serde::{Deserialize, Serialize};

/// 反序列化默认值辅助：返回布尔真值。
fn default_true() -> bool {
    true
}

/// 明文 HTTP 监听配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 监听主机地址；默认 `0.0.0.0` 对外提供数据面服务。
    #[serde(default = "HttpConfig::default_host")]
    pub host: IpAddr,
    #[serde(default = "HttpConfig::default_port")]
    pub port: u16,
}

impl HttpConfig {
    pub fn default_host() -> IpAddr {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    }

    pub fn default_port() -> u16 {
        8000
    }
}

impl Default for HttpConfig {
    fn default() -> Self {
        HttpConfig {
            enabled: true,
            host: Self::default_host(),
            port: Self::default_port(),
        }
    }
}

/// 默认 PROXY protocol 头部读取超时（毫秒）。
fn default_proxy_protocol_timeout_ms() -> u64 {
    3000
}

/// 下游 TLS 终止配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// 监听主机地址；默认 `0.0.0.0` 对外提供数据面服务。
    #[serde(default = "TlsConfig::default_host")]
    pub host: IpAddr,
    #[serde(default = "TlsConfig::default_port")]
    pub port: u16,
    #[serde(default)]
    pub cert: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub enable_h2: bool,
    /// 下游 mTLS 客户端 CA 根证书 PEM 文件路径；设置后自动开启客户端证书校验。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ca_cert: Option<String>,
    /// 开启 mTLS 时是否强制要求客户端提供证书（默认 true；false 表示可选校验）。
    #[serde(default = "default_true")]
    pub client_auth_required: bool,
    /// 是否在 TLS 握手前解析 HAProxy PROXY protocol（v1 / v2）头部透传真实源 IP。
    #[serde(default)]
    pub proxy_protocol: bool,
    /// 允许发送 PROXY protocol 头部的可信代理 IP / CIDR 列表（开启 `proxy_protocol` 时必填）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxy_protocol_trusted_proxies: Vec<String>,
    /// PROXY protocol 头部读取超时（毫秒，默认 3000）。
    #[serde(default = "default_proxy_protocol_timeout_ms")]
    pub proxy_protocol_timeout_ms: u64,
}

impl TlsConfig {
    pub fn default_host() -> IpAddr {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    }

    pub fn default_port() -> u16 {
        8443
    }
}

impl Default for TlsConfig {
    fn default() -> Self {
        TlsConfig {
            enabled: false,
            host: Self::default_host(),
            port: Self::default_port(),
            cert: String::new(),
            key: String::new(),
            enable_h2: false,
            client_ca_cert: None,
            client_auth_required: true,
            proxy_protocol: false,
            proxy_protocol_trusted_proxies: Vec::new(),
            proxy_protocol_timeout_ms: default_proxy_protocol_timeout_ms(),
        }
    }
}

/// 原生 L4 TCP / TLS SNI 透传静态监听端口配置。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct L4ListenerConfig {
    /// 监听主机地址；默认 `0.0.0.0`。
    #[serde(default = "HttpConfig::default_host")]
    pub host: IpAddr,
    /// 监听端口号（端口内路由与后端由动态配置 `l4_routes` 热更新驱动）。
    pub port: u16,
    /// 是否在入站连接首部解析 HAProxy PROXY protocol（v1 / v2）头部。
    #[serde(default)]
    pub proxy_protocol: bool,
    /// 允许发送 PROXY protocol 头部的可信代理 IP / CIDR 列表（开启 `proxy_protocol` 时必填）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trusted_proxies: Vec<String>,
    /// PROXY protocol 头部读取超时（毫秒，默认 3000）。
    #[serde(default = "default_proxy_protocol_timeout_ms")]
    pub proxy_protocol_timeout_ms: u64,
}
