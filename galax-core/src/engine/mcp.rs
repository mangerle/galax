use std::net::{IpAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use url::Url;

use super::Gateway;

/// 从 mcp_services 配置构建 MCP 服务注册表(工具表 + 关联上游)。
pub(crate) fn build_mcp_registry(
    services: &[galax_config::McpServiceConfig],
) -> Result<galax_mcp::McpRegistry> {
    let mut runtimes = Vec::with_capacity(services.len());
    for svc in services {
        if !svc.enabled {
            continue;
        }
        let pairs = match load_openapi_content(&svc.openapi.source).and_then(|content| {
            galax_mcp::openapi::parse_openapi(&content, &svc.openapi.include, &svc.openapi.exclude)
        }) {
            Ok(p) => p,
            Err(e) => {
                log::warn!(
                    "MCP 服务 [{}] 解析 OpenAPI 失败,以空工具表启动: {e}",
                    svc.id
                );
                vec![]
            }
        };
        let upstream = svc
            .upstream
            .as_deref()
            .map(galax_mcp::strip_upstream_prefix)
            .map(str::to_string);
        runtimes.push(Arc::new(galax_mcp::McpServiceRuntime::new(
            svc.id.clone(),
            svc.enabled,
            upstream,
            pairs,
        )));
    }
    Ok(galax_mcp::McpRegistry::new(runtimes))
}

/// 加载 OpenAPI 规范内容:本地文件直接读取,远程 URL 同步拉取,或内联文本。
pub(crate) fn load_openapi_content(source: &galax_config::OpenapiLocation) -> Result<String> {
    use galax_config::OpenapiLocation;
    match source {
        OpenapiLocation::Local { path } => std::fs::read_to_string(path)
            .with_context(|| format!("读取本地 OpenAPI 文件失败: {path}")),
        OpenapiLocation::Inline { content } => Ok(content.clone()),
        OpenapiLocation::Remote { url, .. } => {
            // SSRF 安全防护 (§3.18):阻断私有网段/环回/链路本地 IP 与域名绕过
            validate_remote_url_ssrf(url)?;
            let url_clone = url.clone();
            let fetch = move || {
                let config = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(30)))
                    .build();
                let agent: ureq::Agent = config.into();
                let resp = agent
                    .get(&url_clone)
                    .call()
                    .map_err(|e| anyhow::anyhow!("拉取远程 OpenAPI 失败 [{url_clone}]: {e}"))?;
                use std::io::Read;
                let mut reader = resp.into_body().into_reader().take(8 * 1024 * 1024 + 1);
                let mut content = String::new();
                reader
                    .read_to_string(&mut content)
                    .map_err(|e| anyhow::anyhow!("读取远程 OpenAPI 响应失败: {e}"))?;
                if content.len() > 8 * 1024 * 1024 {
                    bail!("远程 OpenAPI 规范大小超出 8MB 上限 [{url_clone}]");
                }
                Ok(content)
            };

            fetch()
        }
    }
}

/// SSRF 安全防护:校验远程 OpenAPI URL，阻断环回、私有网段、链路本地及元数据 IP (§3.18)。
pub(crate) fn validate_remote_url_ssrf(url_str: &str) -> Result<()> {
    let parsed =
        Url::parse(url_str).with_context(|| format!("无效的远程 OpenAPI URL: {url_str}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        bail!("远程 OpenAPI URL Scheme [{scheme}] 不合法,仅支持 http/https");
    }

    let host_str = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("远程 OpenAPI URL 缺少 Host: {url_str}"))?;

    // 显式拒绝 localhost
    if host_str.eq_ignore_ascii_case("localhost") {
        bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的主机名 localhost");
    }

    // 若 Host 能直接解析为 IpAddr
    if let Ok(ip) = host_str.parse::<IpAddr>() {
        if is_private_or_restricted_ip(ip) {
            bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的私有/环回/元数据 IP [{ip}]");
        }
        return Ok(());
    }

    // 域名场景:通过 DNS 解析域名对应的 IP 列表并逐一查验
    let port = parsed.port_or_known_default().unwrap_or(80);
    let socket_addr_str = format!("{host_str}:{port}");
    if let Ok(addrs) = socket_addr_str.to_socket_addrs() {
        for addr in addrs {
            let ip = addr.ip();
            if is_private_or_restricted_ip(ip) {
                bail!(
                    "远程 OpenAPI URL [{url_str}] 域名 [{host_str}] 解析到的 IP [{ip}] 属于私有/环回/元数据网段"
                );
            }
        }
    }

    Ok(())
}

pub(crate) fn is_private_or_restricted_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ipv4) => {
            let octets = ipv4.octets();
            ipv4.is_loopback()
                || ipv4.is_private()
                || ipv4.is_link_local()
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
                || octets[0] == 0
                || ipv4.is_broadcast()
        }
        IpAddr::V6(ipv6) => {
            let octets = ipv6.octets();
            if let Some(ipv4) = ipv6.to_ipv4_mapped() {
                return is_private_or_restricted_ip(IpAddr::V4(ipv4));
            }
            ipv6.is_loopback()
                || ipv6.is_unspecified()
                || (octets[0] & 0xfe) == 0xfc
                || (octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80)
        }
    }
}

/// MCP 远程 OpenAPI 定时刷新后台服务，由 Pingora 容器统一管理生命周期。
pub struct McpRefreshService {
    gateway: Arc<Gateway>,
}

impl McpRefreshService {
    pub fn new(gateway: Arc<Gateway>) -> Self {
        Self { gateway }
    }
}

#[async_trait::async_trait]
impl pingora::services::Service for McpRefreshService {
    async fn start_service(
        &mut self,
        _fds: Option<pingora::server::ListenFds>,
        mut shutdown: pingora::server::ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("MCP 远程 OpenAPI 定时刷新后台服务已启动");

        use std::collections::HashMap;
        use std::time::{Duration, Instant};
        let mut last_refresh_times: HashMap<String, Instant> = HashMap::new();

        let gateway_clone = self.gateway.clone();
        let base_config_clone = self.gateway.base_config.clone();

        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    let base = base_config_clone.load();
                    for svc in &base.mcp_services {
                        if !svc.enabled {
                            continue;
                        }
                        if let galax_config::OpenapiLocation::Remote {
                            url,
                            refresh_interval,
                        } = &svc.openapi.source
                        {
                            if *refresh_interval == 0 {
                                continue;
                            }
                            let interval = Duration::from_secs(*refresh_interval);
                            let now = Instant::now();
                            let elapsed = last_refresh_times
                                .get(&svc.id)
                                .map(|last| now.duration_since(*last))
                                .unwrap_or(Duration::from_secs(999999));

                            if elapsed >= interval {
                                last_refresh_times.insert(svc.id.clone(), now);

                                let service_id = svc.id.clone();
                                let url_clone = url.clone();
                                let include = svc.openapi.include.clone();
                                let exclude = svc.openapi.exclude.clone();
                                let gateway_ref = gateway_clone.clone();
                                let refresh_interval_val = *refresh_interval;

                                tokio::spawn(async move {
                                    log::info!(
                                        "开始定时拉取远程 MCP 服务 [{}] OpenAPI 规范: {}",
                                        service_id,
                                        url_clone
                                    );

                                    let location = galax_config::OpenapiLocation::Remote {
                                        url: url_clone.clone(),
                                        refresh_interval: refresh_interval_val,
                                    };

                                    let fetch_result = tokio::task::spawn_blocking(move || {
                                        load_openapi_content(&location)
                                    })
                                    .await;

                                    let content = match fetch_result {
                                        Ok(Ok(c)) => c,
                                        Ok(Err(e)) => {
                                            log::error!(
                                                "定时拉取远程 MCP 服务 [{}] OpenAPI 规范失败: {:?}",
                                                service_id,
                                                e
                                            );
                                            return;
                                        }
                                        Err(e) => {
                                            log::error!(
                                                "定时拉取任务 spawn_blocking 失败 [{}]: {:?}",
                                                service_id,
                                                e
                                            );
                                            return;
                                        }
                                    };

                                    match galax_mcp::openapi::parse_openapi(
                                        &content, &include, &exclude,
                                    ) {
                                        Ok(tools) => {
                                            log::info!(
                                                "拉取并成功解析远程 MCP 服务 [{}] OpenAPI 规范",
                                                service_id
                                            );
                                            gateway_ref.update_mcp_service_tools(
                                                &service_id,
                                                tools,
                                            );
                                        }
                                        Err(e) => {
                                            log::error!(
                                                "定时刷新解析 MCP 服务 [{}] OpenAPI 失败: {:?}",
                                                service_id,
                                                e
                                            );
                                        }
                                    }
                                });
                            }
                        }
                    }
                }
                _ = shutdown.changed() => {
                    log::info!("MCP 远程 OpenAPI 定时刷新服务收到优雅停机信号,退出");
                    break;
                }
            }
        }
    }

    fn name(&self) -> &str {
        "McpRefreshService"
    }
}
