//! Redis 驱动配置转换（将 `galax-model::RedisConfig` 映射为 `redis-rs` 单机/集群构建参数）。

use std::fs;
use std::num::NonZeroUsize;
use std::time::Duration;

use anyhow::{Context, Result};
use redis::aio::ConnectionManagerConfig;
use redis::cluster::{ClusterClient, ClusterClientBuilder};
use redis::io::tcp::TcpSettings;
use redis::io::tcp::socket2::TcpKeepalive;
use redis::{
    Client, ClientTlsConfig, ConnectionInfo, IntoConnectionInfo, RedisConnectionInfo,
    TlsCertificates, TlsMode,
};

use galax_model::{
    RedisConfig, RedisTcpConfig, RedisTlsConfig, RedisTopologyConfig, parse_redis_host_port,
};

/// 预构建完成的 `redis-rs` 客户端种子（尚未建立任何网络连接，避免在同步阶段依赖 Tokio Runtime）。
pub(super) enum BuiltRedisClient {
    Standalone {
        client: Client,
        manager_config: ConnectionManagerConfig,
        pool_size: usize,
        command_timeout: Duration,
    },
    Cluster {
        client: ClusterClient,
        command_timeout: Duration,
        health_probe_interval: Option<Duration>,
    },
}

/// 将领域配置转换为 `redis-rs` 客户端构建对象。
///
/// # Errors
/// 节点地址非法、TLS/mTLS 证书文件读取失败或 URL 解析失败时返回错误。
pub(super) fn build_redis_client(config: &RedisConfig) -> Result<BuiltRedisClient> {
    let tcp_settings = build_tcp_settings(&config.tcp);
    let tls_certs = build_tls_certificates(&config.tls)?;
    let command_timeout = Duration::from_millis(config.pool.command_timeout_ms);

    match &config.topology {
        RedisTopologyConfig::Standalone {
            host,
            port,
            database,
        } => {
            let conn_info =
                build_standalone_conn_info(config, host, *port, *database, tcp_settings)?;
            let client = if let Some(certs) = tls_certs {
                Client::build_with_tls(conn_info, certs).context("构建 Redis TLS 客户端失败")?
            } else {
                Client::open(conn_info).context("构建 Redis 单机客户端失败")?
            };
            let manager_config = build_manager_config(config);
            Ok(BuiltRedisClient::Standalone {
                client,
                manager_config,
                pool_size: config.pool.size,
                command_timeout,
            })
        }
        RedisTopologyConfig::Cluster {
            nodes,
            health_probe_interval_secs,
            max_redirections,
        } => {
            let mut infos = Vec::with_capacity(nodes.len());
            for raw in nodes {
                let (host, port) = parse_redis_host_port(raw)
                    .map_err(|msg| anyhow::anyhow!("解析 Redis 集群节点失败: {msg}"))?;
                let url = format_redis_url(&host, port, 0, config.tls.enabled);
                let info = url
                    .as_str()
                    .into_connection_info()
                    .with_context(|| format!("解析 Redis 集群节点 URL [{url}] 失败"))?
                    .set_tcp_settings(tcp_settings.clone());
                infos.push(info);
            }
            let mut builder = ClusterClientBuilder::new(infos)
                .retries((*max_redirections).max(config.pool.max_command_attempts))
                .min_retry_wait(u64::from(config.reconnect.min_delay_ms))
                .max_retry_wait(u64::from(config.reconnect.max_delay_ms))
                .retry_wait_formula(
                    u64::from(config.reconnect.min_delay_ms.max(1)),
                    u64::from(config.reconnect.base.max(1)),
                )
                .connection_timeout(Duration::from_millis(config.pool.connect_timeout_ms))
                .response_timeout(command_timeout)
                .overall_response_timeout(Some(command_timeout))
                .tcp_settings(tcp_settings)
                .connection_concurrency_limit(config.pool.max_command_buffer_len)
                .write_backpressure_boundary(config.pool.max_command_buffer_len);
            if let Some(username) = config.username.as_deref() {
                builder = builder.username(username);
            }
            if let Some(password) = config.password.as_ref() {
                builder = builder.password(password.expose_secret());
            }
            if let Some(max_attempts) = NonZeroUsize::new(config.pool.max_command_attempts as usize)
            {
                builder = builder.max_connection_attempts(max_attempts);
            }
            if config.tls.enabled {
                builder = builder.tls(TlsMode::Secure);
                if let Some(certs) = tls_certs {
                    builder = builder.certs(certs);
                }
            }
            let client = builder.build().context("构建 Redis 集群客户端失败")?;
            let health_probe_interval = (*health_probe_interval_secs > 0)
                .then(|| Duration::from_secs(*health_probe_interval_secs));
            Ok(BuiltRedisClient::Cluster {
                client,
                command_timeout,
                health_probe_interval,
            })
        }
    }
}

fn build_standalone_conn_info(
    config: &RedisConfig,
    host: &str,
    port: u16,
    database: u8,
    tcp_settings: TcpSettings,
) -> Result<ConnectionInfo> {
    let url = format_redis_url(host, port, database, config.tls.enabled);
    let base = url
        .as_str()
        .into_connection_info()
        .with_context(|| format!("解析 Redis 单机 URL [{url}] 失败"))?;
    let mut redis_settings = RedisConnectionInfo::default()
        .set_db(i64::from(database))
        // 默认跳过 CLIENT SETINFO lib-name，避免老版本 Redis 或兼容代理报错并省一次握手 RTT。
        .set_skip_set_lib_name();
    if let Some(username) = config.username.as_deref() {
        redis_settings = redis_settings.set_username(username);
    }
    if let Some(password) = config.password.as_ref() {
        redis_settings = redis_settings.set_password(password.expose_secret());
    }
    Ok(base
        .set_tcp_settings(tcp_settings)
        .set_redis_settings(redis_settings))
}

fn build_manager_config(config: &RedisConfig) -> ConnectionManagerConfig {
    let mut cfg = ConnectionManagerConfig::new()
        .set_min_delay(Duration::from_millis(u64::from(
            config.reconnect.min_delay_ms,
        )))
        .set_max_delay(Duration::from_millis(u64::from(
            config.reconnect.max_delay_ms,
        )))
        .set_exponent_base(config.reconnect.base.max(1) as f32)
        .set_connection_timeout(Some(Duration::from_millis(config.pool.connect_timeout_ms)))
        .set_response_timeout(Some(Duration::from_millis(config.pool.command_timeout_ms)))
        .set_pipeline_buffer_size(config.pool.max_command_buffer_len)
        .set_concurrency_limit(config.pool.max_command_buffer_len)
        .set_write_backpressure_boundary(config.pool.max_command_buffer_len);
    if config.reconnect.max_attempts > 0 {
        cfg = cfg.set_number_of_retries(config.reconnect.max_attempts as usize);
    }
    cfg
}

fn build_tcp_settings(tcp: &RedisTcpConfig) -> TcpSettings {
    let mut settings = TcpSettings::default().set_nodelay(tcp.nodelay);
    if let Some(secs) = tcp.keepalive_secs {
        settings = settings.set_keepalive(TcpKeepalive::new().with_time(Duration::from_secs(secs)));
    }
    if let Some(linger_ms) = tcp.linger_ms {
        settings = settings.set_linger_time(Duration::from_millis(linger_ms));
    }
    settings
}

fn build_tls_certificates(tls: &RedisTlsConfig) -> Result<Option<TlsCertificates>> {
    if !tls.enabled {
        return Ok(None);
    }
    let root_cert = match tls.ca_cert.as_deref() {
        Some(path) if !path.trim().is_empty() => {
            Some(fs::read(path).with_context(|| format!("读取 Redis CA 根证书 [{path}] 失败"))?)
        }
        _ => None,
    };
    let client_tls = if let (Some(cert_path), Some(key)) =
        (tls.client_cert.as_deref(), tls.client_key.as_ref())
        && !cert_path.trim().is_empty()
    {
        let client_cert = fs::read(cert_path)
            .with_context(|| format!("读取 Redis 客户端证书 [{cert_path}] 失败"))?;
        let key_path = key.expose_secret();
        let client_key = fs::read(key_path)
            .with_context(|| format!("读取 Redis 客户端私钥 [{key_path}] 失败"))?;
        Some(ClientTlsConfig {
            client_cert,
            client_key,
        })
    } else {
        None
    };
    if root_cert.is_none() && client_tls.is_none() {
        return Ok(None);
    }
    Ok(Some(TlsCertificates {
        client_tls,
        root_cert,
    }))
}

/// 构造 `redis://` 或 `rediss://` URL（兼容裸 IPv6 地址如 `::1`）。
fn format_redis_url(host: &str, port: u16, database: u8, tls_enabled: bool) -> String {
    let scheme = if tls_enabled { "rediss" } else { "redis" };
    let formatted_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    if database == 0 {
        format!("{scheme}://{formatted_host}:{port}")
    } else {
        format!("{scheme}://{formatted_host}:{port}/{database}")
    }
}
