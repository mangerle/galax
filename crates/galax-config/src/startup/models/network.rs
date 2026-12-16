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
        }
    }
}
