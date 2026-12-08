use std::sync::Arc;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;
use tokio::sync::broadcast;

use galax_common::DiscoveryConfig;
use galax_config::{ConfigEvent, DynamicConfigSpec};
use galax_core::Gateway;

/// 动态配置后台服务。
///
/// 在 Pingora Runtime 内完成 [`DynamicConfigSpec`] → [`ConfigStore`](galax_config::ConfigStore)
/// 的构造、事件订阅、初始配置加载与变更消费。客户端(Nacos 等)的长连接由 Pingora Runtime
/// 持续驱动,避免在临时 Runtime 构造后因 Runtime 销毁导致长连接断开。
///
/// Gateway 以空配置启动,本服务 apply 初始配置后开始接受流量
/// (空窗口期内请求 404,无路由匹配不碰 lb,链路成立)。
///
/// **订阅顺序:先 subscribe() 后 load_config()**——先订阅保证区间内发生的变更
/// 事件一定进入 broadcast 通道;全量重建是幂等的,重复事件无害。
/// 反序会永久丢失区间内的变更(设计文档 §3.3/§5.1)。
///
/// **启动失败语义(fail-fast)**:构造配置仓库、订阅事件、加载初始配置任一步失败,
/// 直接 `exit(1)` 退出进程,交由上层(supervisor / systemd / k8s)重启重试。
/// Pingora 的 `Service::start_service` 返回 `()` 不会让 `run_forever` 整体退出——
/// 单纯 `return` 会导致网关以空配置静默对外吐 404,正是本设计要避免的
/// 「比启动失败更危险」的状态。
///
/// **运行期语义(最终一致)**:收到事件 -> load_config -> apply_config_events
/// 按事件类型增量重建(未涉及维度复用旧 state);Lagged -> load_config -> apply_dynamic
/// 全量恢复(事件丢失时无法判断变化维度)。加载失败仅 log 不退出,网关保留旧配置
/// 继续服务流量,下一次事件/Lagged 仍可触发重试。
pub struct ConfigStoreService {
    gateway: Arc<Gateway>,
    spec: DynamicConfigSpec,
    /// 启动配置的 discovery 源,首次启动时作为 ConfigStore 种子写入(若 ConfigStore 为空),
    /// 之后统一由 ConfigStore(控制台)管理。消除"启动配置源 vs ConfigStore 源共存"。
    startup_discovery: Vec<DiscoveryConfig>,
    /// 本服务使用的 tokio worker 数(来自 gateway.yaml 的 background_threads)
    background_threads: usize,
}

impl ConfigStoreService {
    pub fn new(
        gateway: Arc<Gateway>,
        spec: DynamicConfigSpec,
        startup_discovery: Vec<DiscoveryConfig>,
        background_threads: usize,
    ) -> Self {
        Self {
            gateway,
            spec,
            startup_discovery,
            background_threads,
        }
    }

    /// 启动阶段失败时立即退出进程,交由外部重启重试。
    ///
    /// 选用 `std::process::exit` 而非 `return`:Pingora `Server` 未暴露公共的
    /// shutdown 触发 API(`shutdown_watch` 为私有),Service 提前 return 只结束自身,
    /// `run_forever` 仍会继续,网关将静默以空配置运行。启动阶段无真实流量,
    /// 立即退出由 supervisor 重启是最直接的 fail-fast。
    fn fail_fast(stage: &str, e: anyhow::Error) -> ! {
        log::error!(
            "动态配置启动失败 (fail-fast，交由外部重启重试) [stage={}]: {:?}",
            stage,
            e
        );
        std::process::exit(1);
    }
}

#[async_trait]
impl Service for ConfigStoreService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("动态配置服务已启动");

        // 1. 构造 ConfigStore(在 Pingora Runtime,长连接持续)
        let store = match self.spec.build().await {
            Ok(s) => s,
            Err(e) => Self::fail_fast("构造配置失败", e),
        };
        self.gateway.set_config_store(store.clone());

        // 2. 先订阅事件通道,再加载初始配置(顺序不可反,见头部注释)
        let mut rx = match store.subscribe().await {
            Ok(rx) => rx,
            Err(e) => Self::fail_fast("订阅配置事件失败", e),
        };

        // 3. 加载初始配置并 apply,Gateway 从空配置切换到真实配置。
        //    初始加载失败采用 fail-fast:直接退出,交由外部重启重试,
        //    避免网关以空配置静默运行(所有请求 404,比启动失败更危险)。
        let mut initial = match store.load_config().await {
            Ok(config) => config,
            Err(e) => Self::fail_fast("加载初始配置失败", e),
        };

        // 种子:ConfigStore 无 discovery 源时,把启动配置的 discovery 作为种子写入,
        // 之后统一由 ConfigStore(控制台)管理,消除"启动配置源 vs ConfigStore 源共存"。
        // 空源检查与写入都在 modify_all 闭包内原子完成(后端锁内权威判定):
        // 旧实现先锁外检查再写入,多节点网关(MySQL 后端)或外部工具在窗口内
        // 并发新增的发现源会被种子整体覆盖而丢失。
        if !self.startup_discovery.is_empty() {
            let mut seed = self.startup_discovery.clone();
            for src in &mut seed {
                src.ensure_id();
            }
            let seed_count = seed.len();
            // 闭包内共享的写入标志:FnOnce 闭包捕获 moved 的 seed,标志用 Arc 共享
            let seeded = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seeded_flag = seeded.clone();
            if let Err(e) = store
                .modify_all(Box::new(move |config| {
                    if config.discovery_sources.is_empty() {
                        config.discovery_sources = seed;
                        seeded_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(())
                }))
                .await
            {
                Self::fail_fast("写入 discovery 种子失败", e);
            }
            if seeded.load(std::sync::atomic::Ordering::Relaxed) {
                log::info!(
                    "ConfigStore 无发现源，已将启动配置的 {} 个 discovery 源作为种子写入",
                    seed_count
                );
            } else {
                log::info!("ConfigStore 已有发现源(并发写入),跳过启动配置的 discovery 种子");
            }
            // 无论是否写入种子都重新加载:已存在源时本次加载拿到的是最新权威配置
            initial = match store.load_config().await {
                Ok(config) => config,
                Err(e) => Self::fail_fast("重新加载配置失败", e),
            };
        }

        log::info!(
            "初始动态配置已就绪 [routes={}, global_plugins={}, services={}]",
            initial.routes.len(),
            initial.global_plugins.len(),
            initial.services.len()
        );
        // 初始 apply 同样 fail-fast:load_config 通过但构建失败(路由缺 path 断言、
        // 证书路径不存在、插件参数非法等)时,旧实现静默保留空 state,网关以空配置
        // 吐 404 且进程不退、supervisor 不重启——比启动失败更危险。
        if let Err(e) = self.gateway.apply_dynamic(initial).await {
            Self::fail_fast("应用初始配置", e);
        }

        // 4. 持续消费变更事件。
        //    第二阶段:按 ConfigEvent 细粒度增量重建--未涉及维度复用旧 state(零拷贝),
        //    仅重建变化部分;Lagged(事件丢失)走 apply_dynamic 全量恢复。
        loop {
            tokio::select! {
                result = rx.recv() => {
                    match result {
                        Ok(events) => {
                            // 第二阶段:按 ConfigEvent 细粒度增量重建,未涉及维度复用旧 state。
                            // 运行期加载失败带退避重试(最多 3 次):事件已被消费,
                            // 若失败是瞬时的(MySQL 查询超时/Nacos 拉取抖动)且之后
                            // 无新事件,旧实现停留在旧配置直到下一次变更;重试后仍失败
                            // 才放弃,保留旧配置等待后续事件。
                            let mut attempts = 0u32;
                            let config: Option<galax_common::DynamicConfig> = loop {
                                match store.load_config().await {
                                    Ok(config) => break Some(config),
                                    Err(e) => {
                                        attempts += 1;
                                        if attempts >= 3 {
                                            log::error!(
                                                "加载配置失败(已重试 {attempts} 次)，保留旧配置继续提供服务: {:?}",
                                                e
                                            );
                                            break None;
                                        }
                                        log::warn!(
                                            "加载配置失败(第 {attempts} 次)，{} 秒后重试: {:?}",
                                            1 << attempts,
                                            e
                                        );
                                        tokio::select! {
                                            _ = tokio::time::sleep(std::time::Duration::from_secs(
                                                1 << attempts,
                                            )) => {}
                                            _ = shutdown.changed() => {
                                                log::info!("动态配置服务重试等待期间收到停机信号，正在退出");
                                                self.gateway.shutdown();
                                                break None;
                                            }
                                        }
                                    }
                                }
                            };
                            if let Some(config) = config {
                                log::info!(
                                    "收到配置变更事件 [count={}, summary={}]，开始增量应用",
                                    events.len(),
                                    summarize_events(&events)
                                );
                                self.gateway.apply_config_events(config, &events).await;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            // broadcast 缓冲溢出:早期事件已被覆盖,全量恢复即可。
                            // 恢复失败也只 log 不退出循环——退出会导致配置变更永远不再被应用且无告警。
                            log::warn!("配置事件落后 {} 批，尝试全量恢复", n);
                            match store.load_config().await {
                                Ok(config) => {
                                    // 运行期全量恢复失败仅 log:保留旧配置,等待下一次事件重试
                                    if let Err(e) = self.gateway.apply_dynamic(config).await {
                                        log::error!(
                                            "订阅落后全量恢复失败，保留旧配置继续提供服务: {:?}",
                                            e
                                        );
                                    }
                                }
                                Err(e) => log::error!("订阅落后恢复时加载配置失败，保留旧配置继续提供服务: {:?}", e),
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            log::warn!("配置事件通道已关闭，监听服务已退出");
                            break;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    log::info!("配置监听服务收到优雅停机信号，触发全网关取消并退出");
                    self.gateway.shutdown();
                    break;
                }
            }
        }
    }

    fn name(&self) -> &str {
        "ConfigStoreService"
    }

    /// 控制面服务线程数取自 gateway.yaml 的 `background_threads`:覆盖全局
    /// pingora.threads(4),否则每个服务都占 4 线程,线程数被服务数成倍放大。
    fn threads(&self) -> Option<usize> {
        Some(self.background_threads)
    }
}

/// 将一批事件汇总为简短类型名列表,供变更日志输出「更新了什么」而非全量统计。
///
/// 如 `"DomainUpserted"` / `"RouteCreated, GlobalPluginUpserted"`。
/// 增量重建日志应反映具体变化维度,而非 `routes=N` 这种与本次变更无关的全量计数。
fn summarize_events(events: &[ConfigEvent]) -> String {
    let names: Vec<&str> = events
        .iter()
        .map(|e| match e {
            ConfigEvent::RouteCreated(_) => "RouteCreated",
            ConfigEvent::RouteUpdated(_) => "RouteUpdated",
            ConfigEvent::RouteOrderChanged(_) => "RouteOrderChanged",
            ConfigEvent::RouteDeleted(_) => "RouteDeleted",
            ConfigEvent::GlobalPluginUpserted(_) => "GlobalPluginUpserted",
            ConfigEvent::GlobalPluginDeleted(_) => "GlobalPluginDeleted",
            ConfigEvent::ServiceUpserted(_, _) => "ServiceUpserted",
            ConfigEvent::ServiceDeleted(_) => "ServiceDeleted",
            ConfigEvent::CertificateUpserted(_) => "CertificateUpserted",
            ConfigEvent::CertificateDeleted(_) => "CertificateDeleted",
            ConfigEvent::DomainUpserted(_) => "DomainUpserted",
            ConfigEvent::DomainDeleted(_) => "DomainDeleted",
            ConfigEvent::McpServiceUpserted(_) => "McpServiceUpserted",
            ConfigEvent::McpServiceDeleted(_) => "McpServiceDeleted",
            ConfigEvent::DiscoverySourceUpserted(_) => "DiscoverySourceUpserted",
            ConfigEvent::DiscoverySourceDeleted(_) => "DiscoverySourceDeleted",
            ConfigEvent::UserUpserted(_) => "UserUpserted",
            ConfigEvent::UserDeleted(_) => "UserDeleted",
            ConfigEvent::FullReload(_) => "FullReload",
        })
        .collect();
    names.join(", ")
}
