//! 独立管理端进程配置模型。

use std::net::{IpAddr, Ipv4Addr};

use galax_model::SecretString;
use serde::{Deserialize, Serialize};

use super::dynamic_source::DynamicConfigSpec;
use galax_model::logging::LogConfig;

/// 管理端数据库配置（独立于动态配置中心数据库）。
///
/// 仅管理端进程使用，保存用户账号、审计日志、共享登录限流与节点注册数据；
/// 网关数据面与配置中心均不访问该连接。
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminDatabaseConfig {
    /// 管理端 MySQL 连接串（建议独立 schema 与独立账号），例如
    /// `mysql://galax_console:secret@127.0.0.1:3306/galax_console`
    pub url: String,
    /// 可选 TLS SNI 服务器名覆盖
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_sni_servername: Option<String>,
}

impl std::fmt::Debug for AdminDatabaseConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminDatabaseConfig")
            .field("url", &galax_model::secret::mask_mysql_url(&self.url))
            .field("tls_sni_servername", &self.tls_sni_servername)
            .finish()
    }
}

/// 数据面节点向独立管理端注册心跳所需的配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeRegistrationConfig {
    /// 管理端地址；配置后节点周期上报注册心跳（例如 `http://console-host:9001`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 节点内部接口与心跳共享令牌；配置 `url` 时必填
    #[serde(default)]
    pub token: SecretString,
}

/// 独立管理端服务端配置（与数据面网关配置完全分离）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleAdminConfig {
    /// 监听主机地址；默认 `0.0.0.0` 对外提供管理端服务，仅需本机访问时可显式配置 `127.0.0.1`。
    #[serde(default = "ConsoleAdminConfig::default_host")]
    pub host: IpAddr,
    #[serde(default = "ConsoleAdminConfig::default_port")]
    pub port: u16,
    #[serde(default)]
    pub jwt_secret: SecretString,
    #[serde(default)]
    pub tls_cert: Option<String>,
    #[serde(default)]
    pub tls_key: Option<String>,
    /// 管理端独立数据库配置（必填）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<AdminDatabaseConfig>,
    /// 节点内部接口与心跳共享令牌（必填）
    #[serde(default)]
    pub token: SecretString,
}

impl ConsoleAdminConfig {
    /// 管理端默认监听主机（对外监听所有网卡）。
    pub fn default_host() -> IpAddr {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    }

    /// 管理端默认监听端口。
    pub fn default_port() -> u16 {
        9001
    }
}

impl Default for ConsoleAdminConfig {
    fn default() -> Self {
        Self {
            host: Self::default_host(),
            port: Self::default_port(),
            jwt_secret: SecretString::default(),
            tls_cert: None,
            tls_key: None,
            database: None,
            token: SecretString::default(),
        }
    }
}

/// 独立管理端进程启动配置。
///
/// 管理端只需要动态配置源、日志配置与管理端服务配置，不包含数据面监听端口或
/// Pingora 配置；通过独立二进制 `galax-console -c configs/console.yaml` 加载。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleServerConfig {
    pub dynamic_config: DynamicConfigSpec,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub console: ConsoleAdminConfig,
}
