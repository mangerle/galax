//! Redis 分布式协同后端启动配置模型（支持单机 Standalone 与集群 Cluster 双模式）。
//!
//! 位于 `gateway.yaml` 的 `redis` 段；关闭（`enabled: false`，默认）时不建立任何网络连接，
//! 也不影响本地内存限流、无状态 Cookie 会话等单机能力。

use serde::{Deserialize, Serialize};

use crate::secret::SecretString;

mod validation;

pub use validation::parse_redis_host_port;

/// Redis 分布式后端启动配置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisConfig {
    /// 是否启用 Redis 分布式后端（默认 `false`）。
    #[serde(default)]
    pub enabled: bool,
    /// 部署拓扑配置：单机（`standalone`）或集群（`cluster`）。
    #[serde(default)]
    pub topology: RedisTopologyConfig,
    /// 可选 ACL 用户名（Redis 6+）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// 可选认证密码（使用 [`SecretString`] 防止日志/Debug 泄漏）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<SecretString>,
    /// 全局键空间前缀（默认 `"galax:"`），避免多套环境共享同一 Redis 时键冲突。
    #[serde(default = "RedisConfig::default_key_prefix")]
    pub key_prefix: String,
    /// TLS / mTLS 传输加密配置。
    #[serde(default)]
    pub tls: RedisTlsConfig,
    /// 连接池与超时、背压配置。
    #[serde(default)]
    pub pool: RedisPoolConfig,
    /// 重连退避与无响应连接检测配置。
    #[serde(default)]
    pub reconnect: RedisReconnectConfig,
    /// TCP 套接字调优参数（`nodelay` / `keepalive` / `linger` / `ttl`）。
    #[serde(default)]
    pub tcp: RedisTcpConfig,
}

impl Default for RedisConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            topology: RedisTopologyConfig::default(),
            username: None,
            password: None,
            key_prefix: Self::default_key_prefix(),
            tls: RedisTlsConfig::default(),
            pool: RedisPoolConfig::default(),
            reconnect: RedisReconnectConfig::default(),
            tcp: RedisTcpConfig::default(),
        }
    }
}

impl RedisConfig {
    fn default_key_prefix() -> String {
        "galax:".to_string()
    }
}

/// Redis 部署拓扑配置（单机与集群互斥建模，避免非法字段组合）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum RedisTopologyConfig {
    /// 单机模式（Standalone）。
    Standalone {
        /// Redis 服务端主机名或 IP（默认 `"127.0.0.1"`）。
        #[serde(default = "RedisTopologyConfig::default_host")]
        host: String,
        /// Redis 服务端端口（默认 `6379`）。
        #[serde(default = "RedisTopologyConfig::default_port")]
        port: u16,
        /// 逻辑数据库编号（默认 `0`）。
        #[serde(default)]
        database: u8,
    },
    /// 集群模式（Cluster）。
    Cluster {
        /// 集群种子节点列表（`host:port` 格式，至少配置一个可达节点）。
        nodes: Vec<String>,
        /// 后台定期执行 `CLUSTER SLOTS` 探活与更新 `is_connected()` 状态的间隔秒数；
        /// 默认 `30` 秒，`0` 表示使用默认健康探活间隔（15 秒）。
        ///
        /// 注意：该参数仅做周期探活；实际集群槽位路由表刷新由 `redis-rs` 在遇到
        /// `MOVED`/`ASK` 重定向或连接断开时自动触发。
        #[serde(default = "RedisTopologyConfig::default_health_probe_interval_secs")]
        health_probe_interval_secs: u64,
        /// 单条命令允许跟随 `MOVED`/`ASK` 重定向与重试的基线次数（默认 `5`）。
        #[serde(default = "RedisTopologyConfig::default_max_redirections")]
        max_redirections: u32,
    },
}

impl Default for RedisTopologyConfig {
    fn default() -> Self {
        Self::Standalone {
            host: Self::default_host(),
            port: Self::default_port(),
            database: 0,
        }
    }
}

impl RedisTopologyConfig {
    fn default_host() -> String {
        "127.0.0.1".to_string()
    }

    const fn default_port() -> u16 {
        6379
    }

    const fn default_health_probe_interval_secs() -> u64 {
        30
    }

    const fn default_max_redirections() -> u32 {
        5
    }
}

/// Redis TLS / mTLS 传输加密配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisTlsConfig {
    /// 是否启用 TLS 加密连接（默认 `false`）。
    #[serde(default)]
    pub enabled: bool,
    /// 可选自定义 CA 根证书 PEM 文件路径；未设置时使用系统根证书库。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
    /// 可选客户端证书 PEM 文件路径（与 `client_key` 成对配置以启用 mTLS）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,
    /// 可选客户端私钥 PEM 文件路径（与 `client_cert` 成对配置以启用 mTLS）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<SecretString>,
}

/// Redis 连接池、超时与背压配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisPoolConfig {
    /// 单机模式下并发轮询的多路复用 `ConnectionManager` 连接数量（默认 `4`，范围 `1..=128`；
    /// 集群模式复用共享 `ClusterConnection`）。
    #[serde(default = "RedisPoolConfig::default_size")]
    pub size: usize,
    /// 内部命令并发与写背压队列容量上限（默认 `1024`，范围 `16..=65536`）。
    #[serde(default = "RedisPoolConfig::default_max_command_buffer_len")]
    pub max_command_buffer_len: usize,
    /// TCP/TLS 建连超时（毫秒，默认 `5000`）。
    #[serde(default = "RedisPoolConfig::default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// 常规命令默认超时（毫秒，默认 `200`）。
    #[serde(default = "RedisPoolConfig::default_command_timeout_ms")]
    pub command_timeout_ms: u64,
    /// 集群建连/命令因连接闪断触发的最大尝试次数（默认 `3`，范围 `1..=10`）。
    #[serde(default = "RedisPoolConfig::default_max_command_attempts")]
    pub max_command_attempts: u32,
    /// 网关启动时若首次连接 Redis 失败是否触发控制面关键故障并拒绝就绪（默认 `false`：降级启动并后台重连）。
    #[serde(default)]
    pub fail_fast: bool,
}

impl Default for RedisPoolConfig {
    fn default() -> Self {
        Self {
            size: Self::default_size(),
            max_command_buffer_len: Self::default_max_command_buffer_len(),
            connect_timeout_ms: Self::default_connect_timeout_ms(),
            command_timeout_ms: Self::default_command_timeout_ms(),
            max_command_attempts: Self::default_max_command_attempts(),
            fail_fast: false,
        }
    }
}

impl RedisPoolConfig {
    const fn default_size() -> usize {
        4
    }

    const fn default_max_command_buffer_len() -> usize {
        1024
    }

    const fn default_connect_timeout_ms() -> u64 {
        5000
    }

    const fn default_command_timeout_ms() -> u64 {
        200
    }

    const fn default_max_command_attempts() -> u32 {
        3
    }
}

/// Redis 指数退避重连配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisReconnectConfig {
    /// 单机重连最大重试次数（默认 `0` 表示沿用 `redis-rs` 默认策略）。
    #[serde(default)]
    pub max_attempts: u32,
    /// 初始重连延迟（毫秒，默认 `100`）。
    #[serde(default = "RedisReconnectConfig::default_min_delay_ms")]
    pub min_delay_ms: u32,
    /// 最大重连延迟（毫秒，默认 `10000`）。
    #[serde(default = "RedisReconnectConfig::default_max_delay_ms")]
    pub max_delay_ms: u32,
    /// 指数退避底数（默认 `2`，必须 `>= 2`）。
    #[serde(default = "RedisReconnectConfig::default_base")]
    pub base: u32,
}

impl Default for RedisReconnectConfig {
    fn default() -> Self {
        Self {
            max_attempts: 0,
            min_delay_ms: Self::default_min_delay_ms(),
            max_delay_ms: Self::default_max_delay_ms(),
            base: Self::default_base(),
        }
    }
}

impl RedisReconnectConfig {
    const fn default_min_delay_ms() -> u32 {
        100
    }

    const fn default_max_delay_ms() -> u32 {
        10_000
    }

    const fn default_base() -> u32 {
        2
    }
}

/// Redis TCP 套接字参数配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedisTcpConfig {
    /// 是否禁用 Nagle 算法（`TCP_NODELAY`，默认 `true` 以降低低延迟命令 RTT）。
    #[serde(default = "RedisTcpConfig::default_nodelay")]
    pub nodelay: bool,
    /// TCP Keepalive 空闲探测时间（秒，默认 `Some(30)`）。
    #[serde(default = "RedisTcpConfig::default_keepalive_secs")]
    pub keepalive_secs: Option<u64>,
    /// 可选 `SO_LINGER` 毫秒数。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linger_ms: Option<u64>,
}

impl Default for RedisTcpConfig {
    fn default() -> Self {
        Self {
            nodelay: true,
            keepalive_secs: Self::default_keepalive_secs(),
            linger_ms: None,
        }
    }
}

impl RedisTcpConfig {
    const fn default_nodelay() -> bool {
        true
    }

    const fn default_keepalive_secs() -> Option<u64> {
        Some(30)
    }
}
