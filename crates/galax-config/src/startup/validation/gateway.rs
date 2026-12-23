//! 网关数据面启动配置校验。

use std::fs;

use anyhow::Context;

use super::super::models::GatewayConfig;
use super::{MIN_NODE_TOKEN_LEN, validate_http_endpoint, validate_private_key_permissions};
use galax_plugin_schema::ip_pattern::{IpPattern, parse_ip_pattern};

/// 解析并校验入站 PROXY protocol 的可信代理 IP / CIDR 白名单（启动校验与运行期挂载共享唯一真源）。
///
/// # Errors
/// 任一条目不是合法的 IP / CIDR 模式时返回附带作用域上下文的中文错误。
pub fn parse_trusted_proxy_list(scope: &str, raw: &[String]) -> anyhow::Result<Vec<IpPattern>> {
    let mut parsed = Vec::with_capacity(raw.len());
    for pattern in raw {
        let item = parse_ip_pattern(pattern)
            .with_context(|| format!("{scope} 的可信代理项 [{pattern}] 非法"))?;
        parsed.push(item);
    }
    Ok(parsed)
}

/// 校验入站 PROXY protocol 配置安全性：开启时必须提供非空合法的 `trusted_proxies` 白名单。
fn validate_proxy_protocol_settings(
    scope: &str,
    enabled: bool,
    trusted_proxies: &[String],
    timeout_ms: u64,
) -> anyhow::Result<()> {
    if !enabled {
        return Ok(());
    }
    if trusted_proxies.is_empty() {
        anyhow::bail!(
            "{scope} 开启 proxy_protocol 时必须配置非空的 trusted_proxies 可信代理白名单"
        );
    }
    if timeout_ms == 0 {
        anyhow::bail!("{scope} 的 proxy_protocol_timeout_ms 必须大于 0");
    }
    let _ = parse_trusted_proxy_list(scope, trusted_proxies)?;
    Ok(())
}

impl GatewayConfig {
    /// 校验网关数据面启动配置语义。
    ///
    /// # Errors
    /// 监听端口、TLS、可观测性、动态配置源或节点注册配置非法时返回错误。
    pub fn validate(&self) -> anyhow::Result<()> {
        self.ensure_at_least_one_listener()?;
        self.dynamic_config.validate()?;
        self.validate_http_port()?;
        self.validate_tls()?;
        self.validate_l4_listeners()?;
        self.validate_observability()?;
        self.tracing
            .validate()
            .map_err(|msg| anyhow::anyhow!(msg))?;
        self.validate_redis()?;
        self.ensure_no_port_conflict()?;
        self.validate_node_registration()?;
        self.validate_discovery()?;
        if self.background_threads == 0 {
            anyhow::bail!("background_threads 必须大于 0");
        }
        if !(1..=3600).contains(&self.dynamic_route_poll_interval_secs) {
            anyhow::bail!(
                "dynamic_route_poll_interval_secs({}) 必须在 1..=3600 秒范围内",
                self.dynamic_route_poll_interval_secs
            );
        }
        Ok(())
    }

    fn validate_discovery(&self) -> anyhow::Result<()> {
        if self.discovery.is_empty() {
            return Ok(());
        }
        let mut sources = self.discovery.clone();
        for s in sources.iter_mut() {
            s.ensure_id();
        }
        galax_model::validate_discovery_sources(&sources).context("discovery 段发现源校验失败")?;
        Ok(())
    }

    fn validate_redis(&self) -> anyhow::Result<()> {
        self.redis.validate().map_err(|msg| anyhow::anyhow!(msg))?;
        if !self.redis.enabled || !self.redis.tls.enabled {
            return Ok(());
        }
        if let Some(ca_path) = self.redis.tls.ca_cert.as_deref()
            && !ca_path.trim().is_empty()
        {
            fs::metadata(ca_path)
                .with_context(|| format!("redis.tls.ca_cert 文件不存在: {ca_path}"))?;
        }
        if let Some(cert_path) = self.redis.tls.client_cert.as_deref()
            && !cert_path.trim().is_empty()
        {
            fs::metadata(cert_path)
                .with_context(|| format!("redis.tls.client_cert 文件不存在: {cert_path}"))?;
        }
        if let Some(key) = self.redis.tls.client_key.as_ref() {
            let key_path = key.expose_secret();
            if !key_path.trim().is_empty() {
                fs::metadata(key_path)
                    .with_context(|| format!("redis.tls.client_key 文件不存在: {key_path}"))?;
                validate_private_key_permissions(key_path, "redis.tls.client_key")?;
            }
        }
        Ok(())
    }

    fn ensure_at_least_one_listener(&self) -> anyhow::Result<()> {
        if !self.http.enabled && !self.tls.enabled {
            anyhow::bail!("至少需要启用一个业务监听端口:http.enabled 或 tls.enabled");
        }
        Ok(())
    }

    fn validate_http_port(&self) -> anyhow::Result<()> {
        if self.http.enabled && self.http.port == 0 {
            anyhow::bail!("http.port 不能为 0");
        }
        Ok(())
    }

    fn validate_tls(&self) -> anyhow::Result<()> {
        if !self.tls.enabled {
            return Ok(());
        }
        if self.tls.port == 0 {
            anyhow::bail!("tls.port 不能为 0");
        }
        if self.tls.cert.trim().is_empty() {
            anyhow::bail!("tls.cert 路径不能为空");
        }
        if self.tls.key.trim().is_empty() {
            anyhow::bail!("tls.key 路径不能为空");
        }
        fs::metadata(&self.tls.cert)
            .with_context(|| format!("tls.cert 文件不存在: {}", self.tls.cert))?;
        fs::metadata(&self.tls.key)
            .with_context(|| format!("tls.key 文件不存在: {}", self.tls.key))?;
        validate_private_key_permissions(&self.tls.key, "tls.key")?;
        if let Some(ca_path) = self.tls.client_ca_cert.as_deref() {
            if ca_path.trim().is_empty() {
                anyhow::bail!("tls.client_ca_cert 路径不能为空字符串");
            }
            fs::metadata(ca_path).with_context(|| {
                format!("tls.client_ca_cert 客户端 CA 证书文件不存在: {ca_path}")
            })?;
        }
        validate_proxy_protocol_settings(
            "tls",
            self.tls.proxy_protocol,
            &self.tls.proxy_protocol_trusted_proxies,
            self.tls.proxy_protocol_timeout_ms,
        )?;
        Ok(())
    }

    fn validate_l4_listeners(&self) -> anyhow::Result<()> {
        for listener in &self.l4_listeners {
            if listener.port == 0 {
                continue;
            }
            validate_proxy_protocol_settings(
                &format!("l4_listeners[port={}]", listener.port),
                listener.proxy_protocol,
                &listener.trusted_proxies,
                listener.proxy_protocol_timeout_ms,
            )?;
        }
        Ok(())
    }

    fn validate_observability(&self) -> anyhow::Result<()> {
        if !self.observability.enabled {
            return Ok(());
        }
        if self.observability.port == 0 {
            anyhow::bail!("observability.port 不能为 0");
        }
        if self.http.enabled && self.observability.port == self.http.port {
            anyhow::bail!(
                "observability.port ({}) 不能与 http.port 相同",
                self.observability.port
            );
        }
        if self.tls.enabled && self.observability.port == self.tls.port {
            anyhow::bail!(
                "observability.port ({}) 不能与 tls.port 相同",
                self.observability.port
            );
        }
        let paths = [
            ("live_path", self.observability.live_path.as_str()),
            ("ready_path", self.observability.ready_path.as_str()),
            ("health_path", self.observability.health_path.as_str()),
            ("metrics_path", self.observability.metrics_path.as_str()),
        ];
        for (name, path) in paths {
            if !path.starts_with('/') {
                anyhow::bail!("observability.{name} ({path}) 必须以 / 开头");
            }
        }
        for i in 0..paths.len() {
            for j in (i + 1)..paths.len() {
                if paths[i].1 == paths[j].1 {
                    anyhow::bail!(
                        "observability.{} ({}) 与 observability.{} 路径相同,管理端点必须互异",
                        paths[i].0,
                        paths[i].1,
                        paths[j].0
                    );
                }
            }
        }
        Ok(())
    }

    fn ensure_no_port_conflict(&self) -> anyhow::Result<()> {
        if self.http.enabled && self.tls.enabled && self.http.port == self.tls.port {
            anyhow::bail!("http.port ({}) 不能与 tls.port 相同", self.http.port);
        }
        Ok(())
    }

    fn validate_node_registration(&self) -> anyhow::Result<()> {
        let Some(url) = self.console.url.as_deref() else {
            return Ok(());
        };
        let url = url.trim();
        if url.is_empty() {
            anyhow::bail!("console.url 不能为空字符串");
        }
        validate_http_endpoint(url, "console.url", true, true)?;
        if self.console.token.is_empty() {
            anyhow::bail!("配置 console.url 时必须同时配置 console.token");
        }
        if self.console.token.expose_secret().trim().len() < MIN_NODE_TOKEN_LEN {
            anyhow::bail!(
                "console.token 长度不足: 至少 {MIN_NODE_TOKEN_LEN} 个字符，请使用 `openssl rand -hex 32` 生成"
            );
        }
        if !self.observability.enabled {
            anyhow::bail!("配置 console.url 时必须启用 observability，供独立管理端查询节点运行态");
        }
        Ok(())
    }
}
