use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{IpAddr, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use url::Url;

use super::Gateway;

/// 锁外预取所有 MCP 服务的远程 OpenAPI 规范(拉取 + 解析),供持锁构建消费。
///
/// 若不预取,`build_mcp_registry` 会在网关状态重建(持 state_mutex)期间同步
/// 拉取远程规范——单源超时最长 30s,多源串行 N×30s,期间全部配置事件与
/// 服务发现更新在锁上排队。预取在持锁前并发执行(spawn_blocking 中完成
/// 拉取与解析,不阻塞 async worker),锁内构建直接消费结果,零网络等待。
/// 返回 service_id -> 结果;拉取/解析失败保留 Err,构建侧按原语义降级为
/// 空工具表并告警(与未预取路径一致)。
pub(crate) async fn prefetch_mcp_openapi(
    config: &galax_config::DynamicConfig,
) -> HashMap<String, Result<Vec<galax_mcp::openapi::ParsedToolPair>, String>> {
    let mut result = HashMap::new();
    let mut set = tokio::task::JoinSet::new();
    for svc in &config.mcp_services {
        if !svc.enabled {
            continue;
        }
        if let galax_config::OpenapiLocation::Remote {
            url,
            refresh_interval,
        } = &svc.openapi.source
        {
            let id = svc.id.clone();
            let url = url.clone();
            let refresh_interval = *refresh_interval;
            let include = svc.openapi.include.clone();
            let exclude = svc.openapi.exclude.clone();
            set.spawn(async move {
                let location = galax_config::OpenapiLocation::Remote {
                    url,
                    refresh_interval,
                };
                // 错误统一转 String:预取结果需整体 Clone 供缓存复用
                // (anyhow::Error 不可 Clone,见 PrefetchedOpenapi 别名注释)。
                let outcome = tokio::task::spawn_blocking(move || {
                    load_openapi_content(&location).and_then(|content| {
                        galax_mcp::openapi::parse_openapi(&content, &include, &exclude)
                    })
                })
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("预取任务 join 失败: {e}")));
                let outcome = outcome.map_err(|e| format!("{e:?}"));
                (id, outcome)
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

/// 从 mcp_services 配置构建 MCP 服务注册表(工具表 + 关联上游)。
///
/// `prefetched` 为锁外预取的远程规范解析结果(service_id -> 结果):
/// Remote 源优先消费预取结果(未预取时现场拉取,如初始构建);
/// Local/Inline 源始终现场加载(本地读,开销可忽略)。
pub(crate) fn build_mcp_registry(
    services: &[galax_config::McpServiceConfig],
    prefetched: &HashMap<String, Result<Vec<galax_mcp::openapi::ParsedToolPair>, String>>,
) -> Result<galax_mcp::McpRegistry> {
    let mut runtimes = Vec::with_capacity(services.len());
    for svc in services {
        if !svc.enabled {
            continue;
        }
        let is_remote = matches!(
            svc.openapi.source,
            galax_config::OpenapiLocation::Remote { .. }
        );
        let pairs = if is_remote {
            match prefetched.get(&svc.id) {
                Some(entry) => match entry {
                    Ok(p) => Ok(p.clone()),
                    Err(e) => Err(anyhow::anyhow!("预取失败: {e}")),
                },
                // 未预取(如初始构建):按原路径现场拉取 + 解析
                None => load_openapi_content(&svc.openapi.source).and_then(|content| {
                    galax_mcp::openapi::parse_openapi(
                        &content,
                        &svc.openapi.include,
                        &svc.openapi.exclude,
                    )
                }),
            }
        } else {
            load_openapi_content(&svc.openapi.source).and_then(|content| {
                galax_mcp::openapi::parse_openapi(
                    &content,
                    &svc.openapi.include,
                    &svc.openapi.exclude,
                )
            })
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
        // 保留原始 upstream 字符串(含 lbs:// / lb:h2:// 等 scheme 前缀):
        // 数据面 peer.rs 用 UpstreamTarget::parse 解析前缀决定 TLS/协议,且
        // scheme 前缀优先于 services 段配置。构建期剥前缀会使 lbs:// 的显式
        // TLS 声明永远无法到达解析逻辑(peer.rs 前缀分支成死代码),静默降级明文。
        let upstream = svc.upstream.clone();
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
        OpenapiLocation::Local { path } => {
            // 与远程源一致的大小上限:防止误配超大文件直接 OOM
            const MAX_LOCAL_OPENAPI_BYTES: u64 = 8 * 1024 * 1024;
            let metadata = fs::metadata(path)
                .with_context(|| format!("读取本地 OpenAPI 文件元数据失败: {path}"))?;
            if metadata.len() > MAX_LOCAL_OPENAPI_BYTES {
                bail!(
                    "本地 OpenAPI 文件大小 {} 字节超出 {} 字节上限 [{path}]",
                    metadata.len(),
                    MAX_LOCAL_OPENAPI_BYTES
                );
            }
            fs::read_to_string(path).with_context(|| format!("读取本地 OpenAPI 文件失败: {path}"))
        }
        OpenapiLocation::Inline { content } => Ok(content.clone()),
        OpenapiLocation::Remote { url, .. } => {
            // SSRF 安全防护 (§3.18):阻断私有网段/环回/链路本地 IP 与域名绕过，并提取已校验的 IP 列表
            let validated_addrs = validate_remote_url_ssrf(url)?;
            let url_clone = url.clone();
            let fetch = move || {
                let config = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(30)))
                    // 禁止跟随重定向:validate_remote_url_ssrf 只校验初始 URL 的 IP,
                    // 若放行重定向,响应可被引到任意内网/元数据地址,绕过 SSRF 防护。
                    .max_redirects(0)
                    .build();
                let agent = ureq::Agent::with_parts(
                    config,
                    ureq::unversioned::transport::DefaultConnector::default(),
                    PinnedResolver {
                        addrs: validated_addrs,
                    },
                );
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

/// 绑定已通过 SSRF 校验的固定 SocketAddr 列表的解析器，杜绝 DNS Rebinding TOCTOU 绕过
#[derive(Debug)]
struct PinnedResolver {
    addrs: Vec<std::net::SocketAddr>,
}

impl ureq::unversioned::resolver::Resolver for PinnedResolver {
    fn resolve(
        &self,
        _uri: &http::Uri,
        _config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let mut resolved = self.empty();
        for addr in &self.addrs {
            resolved.push(*addr);
        }
        if resolved.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(resolved)
    }
}

/// SSRF 安全防护:校验远程 OpenAPI URL，阻断环回、私有网段、链路本地及元数据 IP (§3.18)，并返回通过校验的 SocketAddr 列表。
pub(crate) fn validate_remote_url_ssrf(url_str: &str) -> Result<Vec<std::net::SocketAddr>> {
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

    let port = parsed.port_or_known_default().unwrap_or(80);

    // 若 Host 能直接解析为 IpAddr
    if let Ok(ip) = host_str.parse::<IpAddr>() {
        if is_private_or_restricted_ip(ip) {
            bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的私有/环回/元数据 IP [{ip}]");
        }
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }

    // 域名场景:通过 DNS 解析域名对应的 IP 列表并逐一查验
    let socket_addr_str = format!("{host_str}:{port}");
    let mut verified = Vec::new();
    let addrs = socket_addr_str
        .to_socket_addrs()
        .with_context(|| format!("解析远程 OpenAPI 域名失败: {host_str}"))?;
    for addr in addrs {
        let ip = addr.ip();
        if is_private_or_restricted_ip(ip) {
            bail!(
                "远程 OpenAPI URL [{url_str}] 域名 [{host_str}] 解析到的 IP [{ip}] 属于私有/环回/元数据网段"
            );
        }
        verified.push(addr);
    }

    if verified.is_empty() {
        bail!("远程 OpenAPI URL [{url_str}] 域名 [{host_str}] 未解析到任何 IP 地址");
    }

    Ok(verified)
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
                // 198.18.0.0/15:基准测试网段(可被内网使用,常被 SSRF 防护遗漏)
                || (octets[0] == 198 && (octets[1] & 0xfe) == 18)
                // 192.0.0.0/24:IETF 协议保留段
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                // 240.0.0.0/4:保留段(未来使用)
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
                // 2002::/16:6to4 隧道,可封装任意 IPv4 到达内网
                || (octets[0] == 0x20 && octets[1] == 0x02)
                // 2001::/32:Teredo 隧道,同样可绕过网段限制
                || (octets[0] == 0x20 && octets[1] == 0x01)
        }
    }
}

/// 在途标记守卫:进入即持有,任务结束(含所有提前 return 路径)自动移除。
/// 若提前退出不移除,刷新循环对该服务 id 的 insert 永远返回 false,
/// 该服务的定时刷新将永久停摆。
struct InflightGuard<'a>(&'a Mutex<HashSet<String>>, &'a str);

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().remove(self.1);
    }
}

/// 拉取/解析失败后的重试调度:把下次到期时刻设为 `now + min(refresh_interval, 60s)`。
///
/// 不移除到期时刻:移除会让永久不可达源每 5s tick 拉一次(每 5s 一条 error
/// 日志 + 每 5s 一次最长 30s 的超时拉取),与配置的刷新间隔语义完全背离;
/// 也不等满整个 refresh_interval:大间隔(如 3600s)下瞬时故障恢复要等 1 小时。
///
/// 直接记录「下次到期时刻」而非反推「上次刷新时刻」:旧实现用
/// `now - (interval - retry_delay)` 反推,进程刚启动(uptime < 该差值)时
/// checked_sub 下溢回退 `now`,重试被推迟到等满整个 interval——
/// 启动窗口内瞬时故障恢复慢一拍,与「故障恢复快一拍」的设计意图相悖。
fn record_failure_retry(shared: &RefreshSharedState, service_id: &str, interval: Duration) {
    let retry_delay = interval.min(Duration::from_secs(60));
    let due = Instant::now() + retry_delay;
    shared
        .next_due_times
        .lock()
        .insert(service_id.to_string(), due);
}

/// 刷新服务的共享状态:在途集合 + 下次到期时刻。
/// 循环 tick 与拉取任务共享(Arc clone),到期时刻在拉取**完成时**置位。
#[derive(Clone)]
struct RefreshSharedState {
    inflight: Arc<Mutex<HashSet<String>>>,
    next_due_times: Arc<Mutex<HashMap<String, Instant>>>,
}

/// 定时拉取并解析单个 MCP 服务的远程 OpenAPI 规范,成功则热更新工具表。
///
/// 拉取在 `spawn_blocking` 中进行(ureq 是同步客户端),解析与更新回到 async 上下文。
/// 任一步失败仅记录日志,不影响其他服务或下一轮刷新。
/// 刷新时间戳在**完成时**置位(成功)或移除(失败):失败后下一轮 tick 立即重试,
/// 而非等满整个 refresh_interval(启动风暴与故障恢复兼顾)。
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
    // 在途标记:所有退出路径(成功/失败/配置已变)经 guard 自动移除
    let _inflight_guard = InflightGuard(&shared.inflight, &service_id);
    let interval = Duration::from_secs(refresh_interval);
    let location = galax_config::OpenapiLocation::Remote {
        url: url.clone(),
        refresh_interval,
    };
    let fetch_result = tokio::task::spawn_blocking(move || load_openapi_content(&location)).await;
    let content = match fetch_result {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            log::error!(
                "定时拉取远程 MCP 服务 [{}] OpenAPI 规范失败: {:?}",
                service_id,
                e
            );
            record_failure_retry(&shared, &service_id, interval);
            return;
        }
        Err(e) => {
            log::error!("定时拉取任务 spawn_blocking 失败 [{}]: {:?}", service_id, e);
            record_failure_retry(&shared, &service_id, interval);
            return;
        }
    };
    match galax_mcp::openapi::parse_openapi(&content, &include, &exclude) {
        Ok(tools) => {
            // 版本校验:拉取期间配置可能已更新(URL/include/exclude 变更),
            // 旧 URL 解析出的工具表不得覆盖新配置(对照 apply_discovery_source_events 的
            // 「构建期间配置已变则丢弃」模式)。
            let current = gateway.base_config.load();
            let still_current = current
                .mcp_services
                .iter()
                .find(|s| s.id == service_id)
                .map(|s| {
                    matches!(
                        &s.openapi.source,
                        galax_config::OpenapiLocation::Remote {
                            url: cur_url, ..
                        } if cur_url == &url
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
                // 配置已变:移除到期时刻,让新配置按自身节奏重新调度
                shared.next_due_times.lock().remove(&service_id);
                return;
            }
            log::info!("拉取并成功解析远程 MCP 服务 [{}] OpenAPI 规范", service_id);
            if gateway.update_mcp_service_tools(&service_id, tools) {
                // 成功:下次到期时刻 = now + interval,到期后再拉
                shared
                    .next_due_times
                    .lock()
                    .insert(service_id.clone(), Instant::now() + interval);
            }
            // 更新被跳过(拿不到 state_mutex/服务已删除):不记录到期时刻,
            // 下轮 tick 视为到期立即重试,避免热更新窗口内的刷新丢失。
        }
        Err(e) => {
            log::error!(
                "定时刷新解析 MCP 服务 [{}] OpenAPI 失败: {:?}",
                service_id,
                e
            );
            // 解析失败同视为失败
            record_failure_retry(&shared, &service_id, interval);
        }
    }
    // 在途标记由 InflightGuard drop 自动移除,允许下轮(interval 到期后)再次拉取
}

/// MCP 远程 OpenAPI 定时刷新后台服务，由 Pingora 容器统一管理生命周期。
pub struct McpRefreshService {
    gateway: Arc<Gateway>,
    /// 本服务使用的 tokio worker 数(来自 gateway.yaml 的 background_threads)
    background_threads: usize,
}

impl McpRefreshService {
    pub fn new(gateway: Arc<Gateway>, background_threads: usize) -> Self {
        Self {
            gateway,
            background_threads,
        }
    }
}

#[async_trait::async_trait]
impl pingora::services::Service for McpRefreshService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: pingora::server::ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("MCP 远程 OpenAPI 定时刷新后台服务已启动");

        use std::collections::HashMap;
        use std::time::{Duration, Instant};
        // 到期时刻改为 Arc 共享:refresh_one_service 在**拉取完成时**置位
        // (成功 → now + interval;失败 → now + min(interval, 60s))。
        // 拉取期间靠 inflight guard 防重入,语义等价;
        // 若在拉取前置位,上游故障 30s 超时失败后下一轮要等满 refresh_interval
        // 才重试,恢复慢一拍;失败后 60s 内重试一次,既不全弃也不刷屏。
        let shared = RefreshSharedState {
            inflight: Arc::new(Mutex::new(HashSet::new())),
            next_due_times: Arc::new(Mutex::new(HashMap::new())),
        };

        let gateway_clone = self.gateway.clone();
        let base_config_clone = self.gateway.base_config.clone();

        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    let base = base_config_clone.load();
                    {
                        let mut times = shared.next_due_times.lock();
                        // 清理已删除服务的到期时刻:长期运行 + 服务频繁增删时
                        // 防止 next_due_times 无界增长。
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
                        if let galax_config::OpenapiLocation::Remote {
                            url,
                            refresh_interval,
                        } = &svc.openapi.source
                        {
                            if *refresh_interval == 0 {
                                continue;
                            }
                            let now = Instant::now();
                            // None(首次见到)视为到期,直接表达"需要拉取",
                            // 替代旧的 999999s 哨兵魔法数字。
                            // 到期时刻语义:成功置 now+interval,失败置
                            // now+min(interval,60s)(见 record_failure_retry)。
                            let is_due = shared
                                .next_due_times
                                .lock()
                                .get(&svc.id)
                                .is_none_or(|due| now >= *due);

                            if is_due && shared.inflight.lock().insert(svc.id.clone())
                            {
                                tokio::spawn(refresh_one_service(RefreshOneParams {
                                    gateway: gateway_clone.clone(),
                                    shared: shared.clone(),
                                    service_id: svc.id.clone(),
                                    url: url.clone(),
                                    include: svc.openapi.include.clone(),
                                    exclude: svc.openapi.exclude.clone(),
                                    refresh_interval: *refresh_interval,
                                }));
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

    /// 控制面服务线程数取自 gateway.yaml 的 `background_threads`:覆盖全局
    /// pingora.threads(4),否则每个服务都占 4 线程,线程数被服务数成倍放大。
    fn threads(&self) -> Option<usize> {
        Some(self.background_threads)
    }
}
