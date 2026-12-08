use std::sync::Arc;

use crate::handlers::common::LoginRateLimiter;
use galax_config::ConfigStore;
use galax_core::Gateway;
use galax_lb::LoadBalancerRegistry;
use serde::Serialize;
use tokio::sync::Semaphore;

use crate::router::build_app_router;

/// 单个监听端口的启用状态与端口号,用于系统信息只读展示。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortInfo {
    pub enabled: bool,
    pub port: u16,
}

/// 网关运行时系统信息快照。
///
/// 由 `galax` 入口在启动期一次性构造(版本号、启动时间、静态配置关键字段),
/// 经 [`ConsoleService`] 注入 [`AppState`],供系统设置页面只读展示。
/// 全部字段均为静态快照,运行期不变;运行时长由前端基于 `started_at_ms` 自行计算刷新。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemInfo {
    /// 网关版本号,取自 `galax` crate 的 `CARGO_PKG_VERSION`
    pub version: String,
    /// 编译模式, "debug" 或 "release"
    pub build_profile: String,
    /// 进程启动时间(Unix 毫秒时间戳)
    pub started_at_ms: i64,
    /// 明文 HTTP 监听
    pub http: PortInfo,
    /// 下游 TLS(HTTPS) 监听
    pub tls: PortInfo,
    /// 可观测性管理端口
    pub observability: PortInfo,
    /// 控制台监听端口
    pub console_port: u16,
    /// Pingora 工作线程数
    pub pingora_threads: Option<usize>,
    /// 全局建连超时(秒)
    pub connect_timeout_secs: Option<u64>,
    /// 全局读超时(秒)
    pub read_timeout_secs: Option<u64>,
    /// 全局写超时(秒)
    pub write_timeout_secs: Option<u64>,
    /// 全局空闲超时(秒)
    pub idle_timeout_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 空闲探测时间(秒)
    pub tcp_keepalive_idle_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 探测间隔(秒)
    pub tcp_keepalive_interval_secs: Option<u64>,
    /// 全局上游 TCP Keepalive 最大失败次数
    pub tcp_keepalive_count: Option<u64>,
    /// 是否启用服务发现兜底路由自动同步
    pub dynamic_route: bool,
    /// 动态配置源类型:"File" 或 "Nacos"
    pub dynamic_config_type: String,
    /// 动态配置源详情:File 为文件路径,Nacos 为 server_addr + data_id
    pub dynamic_config_detail: String,
    /// 已配置的服务发现源类型列表
    pub discovery_types: Vec<String>,
    /// 日志级别过滤器(配置值,未配置时显示默认 info)
    pub log_level: String,
    /// 日志输出格式
    pub log_format: String,
}

impl SystemInfo {
    /// 从网关静态配置中提取快照并映射构建为系统信息。
    ///
    /// `started_at_ms`(进程启动时间)与 `pingora_threads`(Pingora 工作线程数)均在函数内部
    /// 直接获取,调用方无需提前收集,避免向入口 `main` 泄漏系统信息的组装细节。
    ///
    /// 须在 `config.pingora` 被 `take` 消费之前调用,否则工作线程数将读为 `None`。
    pub fn from_config(
        config: &galax_config::GatewayConfig,
        version: String,
        build_profile: String,
    ) -> Self {
        // 进程启动时间:以本快照构造时刻近似。配置加载与引擎初始化耗时尚不足秒级,
        // 对前端"运行时长"展示无意义;以此换取 main 无需前向收集并穿透传参。
        let started_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let pingora_threads = config
            .pingora
            .as_ref()
            .and_then(|v| v.get("threads"))
            .and_then(|v| v.as_u64())
            .map(|n| n as usize);
        let (dynamic_config_type, dynamic_config_detail) = match &config.dynamic_config {
            galax_config::DynamicConfigSpec::File { path } => ("File".to_string(), path.clone()),
            galax_config::DynamicConfigSpec::Nacos {
                server_addr,
                data_id,
                ..
            } => (
                "Nacos".to_string(),
                format!("{} (data_id={})", server_addr, data_id),
            ),
            galax_config::DynamicConfigSpec::Mysql { url } => (
                "Mysql".to_string(),
                // 脱敏连接串中的用户名:密码段,避免凭证明文出现在系统信息页
                galax_config::store::mysql::mask_mysql_url(url),
            ),
        };
        let discovery_types = config
            .discovery
            .iter()
            .map(|d| d.type_name().to_string())
            .collect::<Vec<_>>();
        let log_format = match config.log.format {
            galax_config::LogFormat::Full => "full",
            galax_config::LogFormat::Compact => "compact",
            galax_config::LogFormat::Pretty => "pretty",
            galax_config::LogFormat::Json => "json",
        };

        let tcp_keepalive = config.timeout.tcp_keepalive.as_ref();

        Self {
            version,
            build_profile,
            started_at_ms,
            http: PortInfo {
                enabled: config.http.enabled,
                port: config.http.port,
            },
            tls: PortInfo {
                enabled: config.tls.enabled,
                port: config.tls.port,
            },
            observability: PortInfo {
                enabled: config.observability.enabled,
                port: config.observability.port,
            },
            console_port: config.console.port,
            pingora_threads,
            connect_timeout_secs: config.timeout.connect,
            read_timeout_secs: config.timeout.read,
            write_timeout_secs: config.timeout.write,
            idle_timeout_secs: config.timeout.idle,
            tcp_keepalive_idle_secs: tcp_keepalive.and_then(|tk| tk.idle),
            tcp_keepalive_interval_secs: tcp_keepalive.and_then(|tk| tk.interval),
            tcp_keepalive_count: tcp_keepalive.and_then(|tk| tk.count),
            dynamic_route: config.dynamic_route,
            dynamic_config_type,
            dynamic_config_detail,
            discovery_types,
            log_level: config
                .log
                .level
                .clone()
                .unwrap_or_else(|| "info".to_string()),
            log_format: log_format.to_string(),
        }
    }
}

/// 控制台全局状态
pub struct AppState {
    pub config_store: Arc<dyn ConfigStore>,
    pub system_info: Arc<SystemInfo>,
    /// 网关核心引擎
    pub gateway: Arc<Gateway>,
    /// 负载均衡器注册表,供控制台查询运行时实时服务实例。
    pub lb_registry: Arc<LoadBalancerRegistry>,
    /// JWT 签名安全密钥字节序列
    pub jwt_secret: Vec<u8>,
    /// 登录失败限流器(按用户名 + IP,防暴力破解)
    pub(crate) login_limiter: LoginRateLimiter,
    /// 首次初始化并发闸(限制 setup/init 并发,缓解 argon2 哈希 DoS)
    pub(crate) setup_semaphore: Arc<Semaphore>,
    /// 配置快照短 TTL 缓存:(快照时刻, 配置快照)。
    /// 避免每个 API 请求都全量解析配置(File 后端大配置下解析可达秒级阻塞);
    /// 写路径成功后立即失效,读路径最多滞后 TTL 后可见新配置。
    pub(crate) config_cache:
        parking_lot::Mutex<Option<(std::time::Instant, Arc<galax_common::DynamicConfig>)>>,
    /// 配置加载 single-flight 锁:缓存过期后 N 个并发请求只放行一个全量加载,
    /// 其余在锁上等待后双检读缓存(旧实现 N 个请求各自 load_config,
    /// N 次磁盘读 + N 次全量 YAML 解析)。
    pub(crate) config_load_lock: tokio::sync::Mutex<()>,
}

impl AppState {
    /// 短 TTL 配置快照读取:命中缓存直接返回 Arc 快照,未命中则全量加载并
    /// 刷新缓存(加载失败不更新缓存,下次请求重试)。
    pub(crate) async fn load_config_cached(
        &self,
    ) -> anyhow::Result<Arc<galax_common::DynamicConfig>> {
        use std::time::{Duration, Instant};
        // 短 TTL:写路径成功后会显式失效缓存,TTL 仅为存储瞬时故障/外部直改的兜底
        const CACHE_TTL: Duration = Duration::from_millis(500);

        let cached: Option<Arc<galax_common::DynamicConfig>> = {
            let cache = self.config_cache.lock();
            cache
                .as_ref()
                .filter(|(ts, _)| ts.elapsed() < CACHE_TTL)
                .map(|(_, cfg)| cfg.clone())
        };
        if let Some(cfg) = cached {
            return Ok(cfg);
        }
        // single-flight:并发未命中时只放行一个全量加载(tokio Mutex 异步感知,
        // 锁上等待不阻塞 worker;加载失败会释放锁,后续请求各自重试)。
        let _guard = self.config_load_lock.lock().await;
        // 双检:等待期间其他请求可能已完成加载并写回缓存
        let cached: Option<Arc<galax_common::DynamicConfig>> = {
            let cache = self.config_cache.lock();
            cache
                .as_ref()
                .filter(|(ts, _)| ts.elapsed() < CACHE_TTL)
                .map(|(_, cfg)| cfg.clone())
        };
        if let Some(cfg) = cached {
            return Ok(cfg);
        }
        let cfg = Arc::new(self.config_store.load_config().await?);
        *self.config_cache.lock() = Some((Instant::now(), cfg.clone()));
        Ok(cfg)
    }

    /// 写路径成功后失效配置快照缓存,保证下一次读立即看到最新配置。
    pub(crate) fn invalidate_config_cache(&self) {
        *self.config_cache.lock() = None;
    }
}

// 统一 API 响应包装
#[derive(serde::Serialize)]
pub struct ApiResponse<T> {
    pub code: u16,
    pub data: T,
    pub message: String,
}

impl<T> ApiResponse<T> {
    pub fn success(data: T) -> Self {
        Self {
            code: 200,
            data,
            message: "success".to_string(),
        }
    }
}

impl SystemInfo {
    /// 网关数据面监听协议与端口:HTTP 启用优先,否则 TLS(HTTPS)。
    /// 供前端拼接 MCP 接入地址等外部端点,避免硬编码端口与配置漂移。
    pub fn gateway_listen_info(&self) -> (&str, u16) {
        if self.http.enabled {
            ("http", self.http.port)
        } else {
            ("https", self.tls.port)
        }
    }
}

// ==================== 5. 内部静态 Axum 启动函数 ====================

/// 进程级指标采集器(CPU/内存/FD):metrics 页面依赖 process_* 指标,
/// 不注册则永远为 0。默认 registry 注册一次(重复注册会报错)。
fn register_process_collector() {
    static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            // prometheus 0.13 无 for_self,按本进程 pid 构造;空命名空间使
            // 指标名保持 process_cpu_seconds_total 等(metrics 页面按此名解析)。
            let collector = prometheus::process_collector::ProcessCollector::new(
                std::process::id() as i32,
                String::new(),
            );
            if let Err(e) = prometheus::default_registry().register(Box::new(collector)) {
                log::warn!("Linux 进程级指标采集器注册失败: {:?}", e);
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            if let Ok(collector) = non_linux_process_collector::NonLinuxProcessCollector::new() {
                if let Err(e) = prometheus::default_registry().register(Box::new(collector)) {
                    log::warn!("进程级指标采集器注册失败: {:?}", e);
                } else {
                    log::info!("进程级指标采集器(sysinfo)注册成功");
                }
            }
        }
    });
}

#[cfg(not(target_os = "linux"))]
mod non_linux_process_collector {
    use prometheus::core::{Collector, Desc};
    use prometheus::proto::MetricFamily;
    use prometheus::{Gauge, Opts};
    use std::sync::Mutex;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    pub struct NonLinuxProcessCollector {
        cpu_total: Gauge,
        resident_memory: Gauge,
        virtual_memory: Gauge,
        descs: Vec<Desc>,
        sys: Mutex<System>,
        pid: Pid,
    }

    impl NonLinuxProcessCollector {
        pub fn new() -> Result<Self, prometheus::Error> {
            let cpu_total = Gauge::with_opts(Opts::new(
                "process_cpu_seconds_total",
                "Total user and system CPU time spent in seconds.",
            ))?;
            let resident_memory = Gauge::with_opts(Opts::new(
                "process_resident_memory_bytes",
                "Resident memory size in bytes.",
            ))?;
            let virtual_memory = Gauge::with_opts(Opts::new(
                "process_virtual_memory_bytes",
                "Virtual memory size in bytes.",
            ))?;

            let mut descs = Vec::new();
            descs.extend(cpu_total.desc().into_iter().cloned());
            descs.extend(resident_memory.desc().into_iter().cloned());
            descs.extend(virtual_memory.desc().into_iter().cloned());

            let pid = Pid::from_u32(std::process::id());
            let mut sys = System::new();
            sys.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[pid]),
                true,
                ProcessRefreshKind::nothing().with_memory().with_cpu(),
            );

            Ok(Self {
                cpu_total,
                resident_memory,
                virtual_memory,
                descs,
                sys: Mutex::new(sys),
                pid,
            })
        }

        fn update_metrics(&self) {
            if let Ok(mut sys) = self.sys.lock() {
                sys.refresh_processes_specifics(
                    ProcessesToUpdate::Some(&[self.pid]),
                    true,
                    ProcessRefreshKind::nothing().with_memory().with_cpu(),
                );
                if let Some(process) = sys.process(self.pid) {
                    self.resident_memory.set(process.memory() as f64);
                    self.virtual_memory.set(process.virtual_memory() as f64);
                    self.cpu_total.set(process.run_time() as f64);
                }
            }
        }
    }

    impl Collector for NonLinuxProcessCollector {
        fn desc(&self) -> Vec<&Desc> {
            self.descs.iter().collect()
        }

        fn collect(&self) -> Vec<MetricFamily> {
            self.update_metrics();
            let mut mfs = Vec::new();
            mfs.extend(self.cpu_total.collect());
            mfs.extend(self.resident_memory.collect());
            mfs.extend(self.virtual_memory.collect());
            mfs
        }
    }
}

struct ConsoleServerParams {
    config_store: Arc<dyn ConfigStore>,
    system_info: SystemInfo,
    jwt_secret: String,
    gateway: Arc<Gateway>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    shutdown_token: tokio_util::sync::CancellationToken,
}

async fn start_console_server(
    params: ConsoleServerParams,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let ConsoleServerParams {
        config_store,
        system_info,
        jwt_secret,
        gateway,
        tls_cert,
        tls_key,
        shutdown_token,
    } = params;
    register_process_collector();
    let lb_registry = gateway.lb_registry.clone();
    let port = system_info.console_port;
    log::info!("正在初始化控制台后台 API 并读取配置源...");

    // jwt_secret 为 base64 编码,解码后用作 JWT HMAC 签名密钥字节。
    // 合法性已在启动期 validate_console 校验,此处解码失败属防御性处理。
    use base64::Engine;
    let jwt_secret_bytes = base64::engine::general_purpose::STANDARD
        .decode(jwt_secret.trim())
        .map_err(|e| format!("console.jwt_secret base64 解码失败: {e}"))?;

    let state = Arc::new(AppState {
        config_store,
        system_info: Arc::new(system_info),
        gateway,
        lb_registry,
        jwt_secret: jwt_secret_bytes,
        login_limiter: LoginRateLimiter::new(),
        setup_semaphore: Arc::new(Semaphore::new(1)),
        config_cache: parking_lot::Mutex::new(None),
        config_load_lock: tokio::sync::Mutex::new(()),
    });

    let app = build_app_router(state);

    let addr = format!("0.0.0.0:{}", port);
    // into_make_service_with_connect_info:登录限流按客户端 IP 维度计数需要真实源地址
    let make_svc = app.into_make_service_with_connect_info::<std::net::SocketAddr>();

    // 可选 TLS:配置证书/私钥后以 HTTPS 监听(登录密码与会话 token 不再明文传输)
    match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => {
            let tls_config = axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert, &key)
                .await
                .map_err(|e| format!("加载控制台 TLS 证书失败(cert={cert}): {e}"))?;
            let handle = axum_server::Handle::new();
            let handle_clone = handle.clone();
            let token_clone = shutdown_token.clone();
            let watch_task = tokio::spawn(async move {
                token_clone.cancelled().await;
                handle_clone.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
            });
            log::info!("控制台服务已成功启动，正在监听地址: https://{}", addr);
            let res = axum_server::bind_rustls(addr.parse()?, tls_config)
                .handle(handle)
                .serve(make_svc)
                .await;
            watch_task.abort();
            res?;
        }
        _ => {
            let listener = tokio::net::TcpListener::bind(&addr).await?;
            log::info!("控制台服务已成功启动，正在监听地址: http://{}", addr);
            axum::serve(listener, make_svc)
                .with_graceful_shutdown(async move {
                    shutdown_token.cancelled().await;
                })
                .await?;
        }
    }
    Ok(())
}

// ==================== 6. 实现 Pingora 的 Service 生命周期接口 ====================

pub struct ConsoleService {
    gateway: Arc<Gateway>,
    system_info: SystemInfo,
    jwt_secret: String,
    /// 可选 TLS 证书/私钥 PEM 路径:配置后控制台以 HTTPS 监听
    tls_cert: Option<String>,
    tls_key: Option<String>,
    /// 本服务使用的 tokio worker 数(来自 gateway.yaml 的 background_threads)
    background_threads: usize,
}

impl ConsoleService {
    pub fn new(
        gateway: Arc<Gateway>,
        system_info: SystemInfo,
        jwt_secret: String,
        tls_cert: Option<String>,
        tls_key: Option<String>,
        background_threads: usize,
    ) -> Self {
        Self {
            gateway,
            system_info,
            jwt_secret,
            tls_cert,
            tls_key,
            background_threads,
        }
    }
}

#[async_trait::async_trait]
impl pingora::services::Service for ConsoleService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: pingora::server::ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("控制台集成服务已启动，等待网关动态配置就绪...");
        let store = loop {
            // 先创建 notified() future 再检查配置:tokio Notify 的 notify_waiters()
            // 只唤醒「调用之后创建」的等待 future。若先检查再创建 future,set_config_store
            // 恰好在检查返回 None 与 future 创建之间触发时,唤醒会丢失,console 在此
            // 永久挂起直至停机(Nacos 监听器 nacos.rs 已用同样的"先建 future 再检查"模式)。
            let notified = self.gateway.config_store_notify().notified();
            if let Some(s) = self.gateway.config_store() {
                break s;
            }
            // 预配置窗口期同样响应优雅停机:仅监听 notified() 会让停机信号
            // 被忽略,进程挂起直到配置仓库就绪(可能永不就绪)。
            tokio::select! {
                _ = notified => {}
                _ = shutdown.changed() => {
                    log::info!("控制台服务在等待配置期间收到优雅停机信号，退出");
                    return;
                }
            }
        };

        log::info!(
            "网关动态配置已就绪，正在拉起嵌入式控制台网页与API服务 (端口: {})...",
            self.system_info.console_port
        );

        // 运行期异常退出后循环重启(带退避):控制台是管理面,一次 bind/serve
        // 失败(如端口被占用后释放、serve 瞬时错误)就永久下线会让运维失去
        // 全部管理入口,直至进程重启。启动失败的根源配置错误由前置校验拦截,
        // 这里兜底的是运行期瞬态故障。
        let mut retry_delay = std::time::Duration::from_secs(1);
        loop {
            let next = tokio::select! {
                res = start_console_server(ConsoleServerParams {
                    config_store: store.clone(),
                    system_info: self.system_info.clone(),
                    jwt_secret: self.jwt_secret.clone(),
                    gateway: self.gateway.clone(),
                    tls_cert: self.tls_cert.clone(),
                    tls_key: self.tls_key.clone(),
                    shutdown_token: self.gateway.shutdown_token(),
                }) => {
                    match res {
                        Ok(()) => {
                            log::info!("控制台服务正常退出");
                            break;
                        }
                        Err(e) => {
                            log::error!("控制台服务异常退出,{} 秒后重启: {:?}", retry_delay.as_secs(), e);
                            Some(retry_delay)
                        }
                    }
                }
                _ = shutdown.changed() => {
                    log::info!("控制台服务收到优雅停机信号，触发全网关取消并退出");
                    self.gateway.shutdown();
                    break;
                }
            };
            if next.is_none() {
                break;
            }
            tokio::select! {
                _ = tokio::time::sleep(retry_delay) => {}
                _ = shutdown.changed() => {
                    log::info!("控制台服务退避等待期间收到停机信号，正在退出");
                    break;
                }
            }
            // 退避封顶 30s:持续失败的场景下日志/重试频率收敛
            retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(30));
        }
    }

    fn name(&self) -> &str {
        "ConsoleService"
    }

    /// 控制面服务线程数取自 gateway.yaml 的 `background_threads`:覆盖全局
    /// pingora.threads(4),否则每个服务都占 4 线程,线程数被服务数成倍放大。
    fn threads(&self) -> Option<usize> {
        Some(self.background_threads)
    }
}
