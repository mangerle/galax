//! Redis 配置语义校验与地址解析模块。

use super::{RedisConfig, RedisTopologyConfig};

/// 解析 `host:port` 集群种子节点地址（兼容 `[::1]:6379` IPv6 字面量）。
///
/// # Errors
/// 缺失端口、主机为空或端口非法（0 或超范围）时返回中文错误。
pub fn parse_redis_host_port(raw: &str) -> Result<(String, u16), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Redis 集群节点地址不能为空".to_string());
    }
    let (host, port_str) = if let Some(rest) = trimmed.strip_prefix('[') {
        let (ipv6, after) = rest
            .split_once(']')
            .ok_or_else(|| format!("Redis 集群 IPv6 节点地址 [{trimmed}] 缺少右方括号"))?;
        let port = after
            .strip_prefix(':')
            .ok_or_else(|| format!("Redis 集群节点地址 [{trimmed}] 缺少端口"))?;
        (ipv6, port)
    } else {
        trimmed
            .rsplit_once(':')
            .ok_or_else(|| format!("Redis 集群节点地址 [{trimmed}] 必须采用 host:port 格式"))?
    };
    let host = host.trim();
    if host.is_empty() {
        return Err(format!("Redis 集群节点地址 [{trimmed}] 主机名不能为空"));
    }
    let port: u16 = port_str
        .parse()
        .map_err(|_| format!("Redis 集群节点地址 [{trimmed}] 端口非法: {port_str}"))?;
    if port == 0 {
        return Err(format!("Redis 集群节点地址 [{trimmed}] 端口不能为 0"));
    }
    Ok((host.to_string(), port))
}

impl RedisConfig {
    /// 校验 Redis 配置合法性；未启用时直接放行。
    ///
    /// # Errors
    /// 节点地址、连接池参数、背压上限、超时、重连策略或 TLS 证书成对性非法时返回中文错误。
    pub fn validate(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        self.validate_topology()?;
        self.validate_pool()?;
        self.validate_reconnect()?;
        self.validate_tls()?;
        self.validate_tcp()?;
        if self.key_prefix.len() > 64 {
            return Err(format!(
                "redis.key_prefix 长度 ({}) 不能超过 64 字节",
                self.key_prefix.len()
            ));
        }
        Ok(())
    }

    fn validate_topology(&self) -> Result<(), String> {
        match &self.topology {
            RedisTopologyConfig::Standalone { host, port, .. } => {
                if host.trim().is_empty() {
                    return Err("redis.topology.host 不能为空".to_string());
                }
                if *port == 0 {
                    return Err("redis.topology.port 不能为 0".to_string());
                }
            }
            RedisTopologyConfig::Cluster {
                nodes,
                health_probe_interval_secs,
                max_redirections,
            } => {
                if nodes.is_empty() {
                    return Err("redis.topology.nodes 在集群模式下至少需要一个节点".to_string());
                }
                for node in nodes {
                    let _ = parse_redis_host_port(node)?;
                }
                if *health_probe_interval_secs > 3600 {
                    return Err(format!(
                        "redis.topology.health_probe_interval_secs ({health_probe_interval_secs}) 不能超过 3600 秒"
                    ));
                }
                if !(1..=32).contains(max_redirections) {
                    return Err(format!(
                        "redis.topology.max_redirections ({max_redirections}) 必须在 1..=32 范围内"
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_pool(&self) -> Result<(), String> {
        let p = &self.pool;
        if !(1..=128).contains(&p.size) {
            return Err(format!(
                "redis.pool.size ({}) 必须在 1..=128 范围内",
                p.size
            ));
        }
        if !(16..=65_536).contains(&p.max_command_buffer_len) {
            return Err(format!(
                "redis.pool.max_command_buffer_len ({}) 必须在 16..=65536 范围内（严禁无界队列）",
                p.max_command_buffer_len
            ));
        }
        if p.connect_timeout_ms == 0 || p.connect_timeout_ms > 60_000 {
            return Err(format!(
                "redis.pool.connect_timeout_ms ({}) 必须在 1..=60000 范围内",
                p.connect_timeout_ms
            ));
        }
        if p.command_timeout_ms == 0 || p.command_timeout_ms > 60_000 {
            return Err(format!(
                "redis.pool.command_timeout_ms ({}) 必须在 1..=60000 范围内",
                p.command_timeout_ms
            ));
        }
        if !(1..=10).contains(&p.max_command_attempts) {
            return Err(format!(
                "redis.pool.max_command_attempts ({}) 必须在 1..=10 范围内",
                p.max_command_attempts
            ));
        }
        Ok(())
    }

    fn validate_reconnect(&self) -> Result<(), String> {
        let r = &self.reconnect;
        if r.min_delay_ms == 0 {
            return Err("redis.reconnect.min_delay_ms 必须大于 0".to_string());
        }
        if r.max_delay_ms < r.min_delay_ms {
            return Err(format!(
                "redis.reconnect.max_delay_ms ({}) 不能小于 min_delay_ms ({})",
                r.max_delay_ms, r.min_delay_ms
            ));
        }
        if r.base < 2 {
            return Err(format!(
                "redis.reconnect.base ({}) 在指数退避模式下必须 >= 2",
                r.base
            ));
        }
        Ok(())
    }

    fn validate_tls(&self) -> Result<(), String> {
        let t = &self.tls;
        let has_cert = t
            .client_cert
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_key = t
            .client_key
            .as_ref()
            .is_some_and(|s| !s.expose_secret().trim().is_empty());
        if has_cert != has_key {
            return Err("redis.tls.client_cert 与 client_key 必须成对配置".to_string());
        }
        if (has_cert || t.ca_cert.is_some()) && !t.enabled {
            return Err("配置 redis.tls 证书前必须将 redis.tls.enabled 设为 true".to_string());
        }
        Ok(())
    }

    fn validate_tcp(&self) -> Result<(), String> {
        if let Some(keepalive) = self.tcp.keepalive_secs
            && keepalive == 0
        {
            return Err("redis.tcp.keepalive_secs 必须大于 0".to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RedisPoolConfig, RedisTlsConfig};

    #[test]
    fn default_redis_config_is_disabled_and_valid() {
        let cfg = RedisConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn cluster_redis_config_validates_nodes_and_refresh() {
        let valid = RedisConfig {
            enabled: true,
            topology: RedisTopologyConfig::Cluster {
                nodes: vec!["10.0.0.1:6379".to_string(), "[::1]:6380".to_string()],
                health_probe_interval_secs: 15,
                max_redirections: 5,
            },
            ..Default::default()
        };
        assert!(valid.validate().is_ok());

        let empty_nodes = RedisConfig {
            enabled: true,
            topology: RedisTopologyConfig::Cluster {
                nodes: vec![],
                health_probe_interval_secs: 30,
                max_redirections: 5,
            },
            ..Default::default()
        };
        assert!(empty_nodes.validate().is_err());

        let unbounded_buf = RedisConfig {
            enabled: true,
            pool: RedisPoolConfig {
                max_command_buffer_len: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            unbounded_buf.validate().is_err(),
            "必须拒绝无界命令队列配置"
        );
    }

    #[test]
    fn tls_requires_paired_client_cert_and_key() {
        let unpaired = RedisConfig {
            enabled: true,
            tls: RedisTlsConfig {
                enabled: true,
                ca_cert: None,
                client_cert: Some("/tmp/client.crt".to_string()),
                client_key: None,
            },
            ..Default::default()
        };
        assert!(unpaired.validate().is_err());
    }

    #[test]
    fn parse_host_port_supports_ipv4_domain_and_ipv6() {
        assert_eq!(
            parse_redis_host_port("10.0.0.1:6379").expect("IPv4 应合法"),
            ("10.0.0.1".to_string(), 6379)
        );
        assert_eq!(
            parse_redis_host_port("redis.internal:6380").expect("域名应合法"),
            ("redis.internal".to_string(), 6380)
        );
        assert_eq!(
            parse_redis_host_port("[fd00::1]:6379").expect("IPv6 应合法"),
            ("fd00::1".to_string(), 6379)
        );
        assert!(parse_redis_host_port("10.0.0.1").is_err());
        assert!(parse_redis_host_port("10.0.0.1:0").is_err());
    }
}
