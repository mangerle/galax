use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use url::Url;

use galax_common::{DynamicConfig, McpServiceConfig, OpenapiLocation};
use galax_mcp::{McpRegistry, McpServiceRuntime, openapi};

use super::Gateway;

/// 远程/本地 OpenAPI 规范大小上限（8MB），防止误配超大文件触发 OOM。
const MAX_OPENAPI_BYTES: usize = 8 * 1024 * 1024;

/// 抗 DNS Rebinding TOCTOU 与 SSRF 的自定义异步 DNS 解析器。
///
/// 在 `reqwest::Client` 实际建连前执行 `tokio::net::lookup_host`，对解析出的每个 IP
/// 执行私有/环回/链路本地/元数据网段拦截，使连接层直接使用同一批已校验地址。
struct SsrfSafeResolver;

impl Resolve for SsrfSafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            if host.eq_ignore_ascii_case("localhost") {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("禁止访问 localhost: {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let mut verified: Vec<SocketAddr> = Vec::new();
            for addr in addrs {
                if is_private_or_restricted_ip(addr.ip()) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!(
                            "域名 [{host}] 解析到受限私有/环回/元数据 IP [{}]",
                            addr.ip()
                        ),
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
                verified.push(addr);
            }
            if verified.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("域名 [{host}] 未解析到可用 IP 地址"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(verified.into_iter()) as Addrs)
        })
    }
}

/// 全局单例异步 OpenAPI 拉取客户端（复用连接池与 DNS 缓存，禁用重定向防 SSRF 绕过）。
static OPENAPI_HTTP_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(Policy::none())
        .dns_resolver(Arc::new(SsrfSafeResolver))
        .build()
        .expect("构建全局 OpenAPI reqwest 客户端失败")
});

/// 锁外异步预取所有已启用 MCP 服务的远程 OpenAPI 规范（拉取 + 解析），供持锁构建消费。
///
/// 避免在持有 `state_mutex` 期间串行等待网络 I/O（N×30s），
/// 拉取失败保留 `Err`，由 `build_mcp_registry` 按原语义告警并降级为空工具表。
pub(crate) async fn prefetch_mcp_openapi(
    config: &DynamicConfig,
) -> HashMap<String, Result<Vec<openapi::ParsedToolPair>, String>> {
    let mut result = HashMap::new();
    let mut set = tokio::task::JoinSet::new();
    for svc in &config.mcp_services {
        if !svc.enabled {
            continue;
        }
        if let OpenapiLocation::Remote { url, .. } = &svc.openapi.source {
            let id = svc.id.clone();
            let url = url.clone();
            let include = svc.openapi.include.clone();
            let exclude = svc.openapi.exclude.clone();
            set.spawn(async move {
                let outcome = match fetch_remote_openapi(&url).await {
                    Ok(content) => tokio::task::spawn_blocking(move || {
                        openapi::parse_openapi(&content, &include, &exclude)
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("解析任务 join 失败: {e}"))),
                    Err(e) => Err(e),
                };
                (id, outcome.map_err(|e| format!("{e:?}")))
            });
        }
    }
    while let Some(res) = set.join_next().await {
        if let Ok((id, outcome)) = res {
            result.insert(id, outcome);
        }
    }
    result
}

/// 从 `mcp_services` 配置构建 MCP 服务注册表（工具表 + 关联上游）。
///
/// `Remote` 源仅消费锁外预取结果，绝不在同步持锁构建期发起网络请求。
pub(crate) fn build_mcp_registry(
    services: &[McpServiceConfig],
    prefetched: &HashMap<String, Result<Vec<openapi::ParsedToolPair>, String>>,
) -> Result<McpRegistry> {
    let mut runtimes = Vec::with_capacity(services.len());
    for svc in services {
        if !svc.enabled {
            continue;
        }
        let pairs = match &svc.openapi.source {
            OpenapiLocation::Remote { .. } => match prefetched.get(&svc.id) {
                Some(Ok(p)) => Ok(p.clone()),
                Some(Err(e)) => Err(anyhow::anyhow!("预取失败: {e}")),
                None => Err(anyhow::anyhow!(
                    "远程 OpenAPI 尚未预取，将由后台刷新任务拉取"
                )),
            },
            local_or_inline => load_local_or_inline_openapi(local_or_inline).and_then(|content| {
                openapi::parse_openapi(&content, &svc.openapi.include, &svc.openapi.exclude)
            }),
        };
        let pairs = match pairs {
            Ok(p) => p,
            Err(e) => {
                log::warn!(
                    "MCP 服务 [{}] 解析 OpenAPI 失败,以空工具表启动: {e}",
                    svc.id
                );
                vec![]
            }
        };
        // 保留原始 upstream 字符串(含 lbs:// / lb:h2:// 等 scheme 前缀)供数据面解析 TLS/协议
        runtimes.push(Arc::new(McpServiceRuntime::new(
            svc.id.clone(),
            svc.enabled,
            svc.upstream.clone(),
            pairs,
        )));
    }
    Ok(McpRegistry::new(runtimes))
}

/// 加载本地文件或内联 OpenAPI 文本（仅处理非远程源）。
fn load_local_or_inline_openapi(source: &OpenapiLocation) -> Result<String> {
    match source {
        OpenapiLocation::Local { path } => {
            let metadata = fs::metadata(path)
                .with_context(|| format!("读取本地 OpenAPI 文件元数据失败: {path}"))?;
            if metadata.len() > MAX_OPENAPI_BYTES as u64 {
                bail!(
                    "本地 OpenAPI 文件大小 {} 字节超出 {} 字节上限 [{path}]",
                    metadata.len(),
                    MAX_OPENAPI_BYTES
                );
            }
            fs::read_to_string(path).with_context(|| format!("读取本地 OpenAPI 文件失败: {path}"))
        }
        OpenapiLocation::Inline { content } => Ok(content.clone()),
        OpenapiLocation::Remote { .. } => bail!("内部错误: 远程 OpenAPI 源必须走异步拉取路径"),
    }
}

/// 异步拉取远程 OpenAPI 规范（带 SSRF 前置校验、禁用重定向与 8MB 流式上限）。
async fn fetch_remote_openapi(url: &str) -> Result<String> {
    validate_remote_url_ssrf(url)?;
    let mut resp = OPENAPI_HTTP_CLIENT
        .get(url)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("拉取远程 OpenAPI 失败 [{url}]: {e}"))?
        .error_for_status()
        .map_err(|e| anyhow::anyhow!("远程 OpenAPI 返回错误状态 [{url}]: {e}"))?;

    if let Some(len) = resp.content_length()
        && len > MAX_OPENAPI_BYTES as u64
    {
        bail!("远程 OpenAPI 规范大小 {len} 超出 8MB 上限 [{url}]");
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| anyhow::anyhow!("流式读取远程 OpenAPI 响应失败 [{url}]: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_OPENAPI_BYTES {
            bail!("远程 OpenAPI 规范大小超出 8MB 上限 [{url}]");
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|e| anyhow::anyhow!("远程 OpenAPI 响应非合法 UTF-8 [{url}]: {e}"))
}

/// SSRF 安全前置校验:校验 URL scheme（仅 http/https）、禁止 `localhost` 及私有/环回/保留 IP 字面量。
///
/// 域名场景的实际 IP 校验在 [`SsrfSafeResolver`] 建连前同步触发，杜绝 DNS Rebinding TOCTOU。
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

    if host_str.eq_ignore_ascii_case("localhost") {
        bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的主机名 localhost");
    }

    let host_unbracketed = host_str.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host_unbracketed.parse::<IpAddr>()
        && is_private_or_restricted_ip(ip)
    {
        bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的私有/环回/元数据 IP [{ip}]");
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
                || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                || (octets[0] & 0xf0) == 0xf0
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
                || (octets[0] == 0x20 && octets[1] == 0x02)
                || (octets[0] == 0x20 && octets[1] == 0x01)
        }
    }
}

/// 在途标记守卫:进入即持有,任务结束(含所有提前 return 路径)自动移除。
struct InflightGuard<'a>(&'a Mutex<HashSet<String>>, &'a str);

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().remove(self.1);
    }
}

/// 拉取/解析失败后的重试调度:把下次到期时刻设为 `now + min(refresh_interval, 60s)`。
fn record_failure_retry(shared: &RefreshSharedState, service_id: &str, interval: Duration) {
    let retry_delay = interval.min(Duration::from_secs(60));
    let due = Instant::now() + retry_delay;
    shared
        .next_due_times
        .lock()
        .insert(service_id.to_string(), due);
}

#[derive(Clone)]
struct RefreshSharedState {
    inflight: Arc<Mutex<HashSet<String>>>,
    next_due_times: Arc<Mutex<HashMap<String, Instant>>>,
}

struct RefreshOneParams {
    gateway: Arc<Gateway>,
    shared: RefreshSharedState,
    service_id: String,
    url: String,
    include: Vec<String>,
    exclude: Vec<String>,
    refresh_interval: u64,
}

async fn refresh_one_service(params: RefreshOneParams) {
    let RefreshOneParams {
        gateway,
        shared,
        service_id,
        url,
        include,
        exclude,
        refresh_interval,
    } = params;
    log::info!(
        "开始定时拉取远程 MCP 服务 [{}] OpenAPI 规范: {}",
        service_id,
        url
    );
    let _inflight_guard = InflightGuard(&shared.inflight, &service_id);
    let interval = Duration::from_secs(refresh_interval);

    let content = match fetch_remote_openapi(&url).await {
        Ok(c) => c,
        Err(e) => {
            log::error!(
                "定时拉取远程 MCP 服务 [{}] OpenAPI 规范失败: {:?}",
                service_id,
                e
            );
            record_failure_retry(&shared, &service_id, interval);
            return;
        }
    };

    let include_for_parse = include.clone();
    let exclude_for_parse = exclude.clone();
    let parsed = tokio::task::spawn_blocking(move || {
        openapi::parse_openapi(&content, &include_for_parse, &exclude_for_parse)
    })
    .await;

    let tools = match parsed {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => {
            log::error!(
                "定时刷新解析 MCP 服务 [{}] OpenAPI 失败: {:?}",
                service_id,
                e
            );
            record_failure_retry(&shared, &service_id, interval);
            return;
        }
        Err(e) => {
            log::error!("定时刷新解析任务异常 [{}]: {:?}", service_id, e);
            record_failure_retry(&shared, &service_id, interval);
            return;
        }
    };

    let current = gateway.base_config.load();
    let still_current = current
        .mcp_services
        .iter()
        .find(|s| s.id == service_id)
        .map(|s| {
            matches!(
                &s.openapi.source,
                OpenapiLocation::Remote { url: cur_url, .. } if cur_url == &url
            ) && s.openapi.include == include
                && s.openapi.exclude == exclude
        })
        .unwrap_or(false);
    drop(current);

    if !still_current {
        log::info!(
            "MCP 服务 [{}] 的 OpenAPI 配置在刷新期间已变更,丢弃旧内容解析结果",
            service_id
        );
        shared.next_due_times.lock().remove(&service_id);
        return;
    }

    log::info!("拉取并成功解析远程 MCP 服务 [{}] OpenAPI 规范", service_id);
    if gateway.update_mcp_service_tools(&service_id, tools) {
        shared
            .next_due_times
            .lock()
            .insert(service_id.clone(), Instant::now() + interval);
    }
}

/// MCP 远程 OpenAPI 定时刷新后台循环：由控制面 `JoinSet` 托管，监听 `gateway.shutdown_token()` 优雅退出。
pub async fn run_mcp_refresh_loop(gateway: Arc<Gateway>) {
    log::info!("MCP 远程 OpenAPI 定时刷新后台任务已启动");

    let shared = RefreshSharedState {
        inflight: Arc::new(Mutex::new(HashSet::new())),
        next_due_times: Arc::new(Mutex::new(HashMap::new())),
    };

    let shutdown = gateway.shutdown_token();
    let base_config_clone = gateway.base_config.clone();
    let mut refresh_tasks = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                while refresh_tasks.try_join_next().is_some() {}

                let base = base_config_clone.load();
                {
                    let mut times = shared.next_due_times.lock();
                    let live: HashSet<&str> = base
                        .mcp_services
                        .iter()
                        .filter(|s| s.enabled)
                        .map(|s| s.id.as_str())
                        .collect();
                    times.retain(|k, _| live.contains(k.as_str()));
                }
                for svc in &base.mcp_services {
                    if !svc.enabled {
                        continue;
                    }
                    if let OpenapiLocation::Remote {
                        url,
                        refresh_interval,
                    } = &svc.openapi.source
                    {
                        if *refresh_interval == 0 {
                            continue;
                        }
                        let now = Instant::now();
                        let is_due = shared
                            .next_due_times
                            .lock()
                            .get(&svc.id)
                            .is_none_or(|due| now >= *due);

                        if is_due && shared.inflight.lock().insert(svc.id.clone()) {
                            let params = RefreshOneParams {
                                gateway: gateway.clone(),
                                shared: shared.clone(),
                                service_id: svc.id.clone(),
                                url: url.clone(),
                                include: svc.openapi.include.clone(),
                                exclude: svc.openapi.exclude.clone(),
                                refresh_interval: *refresh_interval,
                            };
                            let token = shutdown.clone();
                            refresh_tasks.spawn(async move {
                                tokio::select! {
                                    _ = refresh_one_service(params) => {}
                                    _ = token.cancelled() => {}
                                }
                            });
                        }
                    }
                }
            }
            _ = shutdown.cancelled() => {
                log::info!("MCP 远程 OpenAPI 定时刷新任务收到优雅停机信号,等待在途任务退出");
                refresh_tasks.abort_all();
                while refresh_tasks.join_next().await.is_some() {}
                break;
            }
        }
    }
}
