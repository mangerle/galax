use std::sync::Arc;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;
use tokio::sync::broadcast;

use galax_config::DynamicConfigSpec;
use galax_core::Gateway;

/// 动态配置仓库后台服务。
///
/// 在 Pingora Runtime 内完成 [`DynamicConfigSpec`] → [`ConfigStore`](galax_config::ConfigStore)
/// 的构造、事件订阅、初始配置加载与变更消费。客户端(Nacos 等)的长连接由 Pingora Runtime
/// 持续驱动,避免在临时 Runtime 构造后因 Runtime 销毁导致长连接断开。
///
/// Gateway 以空配置启动,本服务 apply 初始配置后开始接受流量
/// (空窗口期内请求 404,无路由匹配不碰 lb,链路成立)。
///
/// **订阅顺序:先 subscribe() 后 load_config()**——先订阅保证区间内发生的变更
/// 事件一定进入 broadcast 通道;第一阶段全量重建是幂等的,重复事件无害。
/// 反序会永久丢失区间内的变更(设计文档 §3.3/§5.1)。
///
/// **启动失败语义(fail-fast)**:构造配置仓库、订阅事件、加载初始配置任一步失败,
/// 直接 `exit(1)` 退出进程,交由上层(supervisor / systemd / k8s)重启重试。
/// Pingora 的 `Service::start_service` 返回 `()` 不会让 `run_forever` 整体退出——
/// 单纯 `return` 会导致网关以空配置静默对外吐 404,正是本设计要避免的
/// 「比启动失败更危险」的状态。
///
/// **运行期语义(最终一致)**:收到事件(或 Lagged)→ load_config → apply_dynamic 全量重建
/// (第一阶段,行为等价于原 watch 全量推送);加载失败仅 log 不退出,
/// 网关保留旧配置继续服务流量,下一次事件/Lagged 仍可触发重试。
pub struct ConfigStoreService {
    gateway: Arc<Gateway>,
    spec: DynamicConfigSpec,
}

impl ConfigStoreService {
    pub fn new(gateway: Arc<Gateway>, spec: DynamicConfigSpec) -> Self {
        Self { gateway, spec }
    }

    /// 启动阶段失败时立即退出进程,交由外部重启重试。
    ///
    /// 选用 `std::process::exit` 而非 `return`:Pingora `Server` 未暴露公共的
    /// shutdown 触发 API(`shutdown_watch` 为私有),Service 提前 return 只结束自身,
    /// `run_forever` 仍会继续,网关将静默以空配置运行。启动阶段无真实流量,
    /// 立即退出由 supervisor 重启是最直接的 fail-fast。
    fn fail_fast(stage: &str, e: anyhow::Error) -> ! {
        log::error!(
            "动态配置仓库启动失败(fail-fast,交由外部重启重试) [{}]: {:?}",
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
        log::info!("动态配置仓库服务已启动");

        // 1. 构造 ConfigStore(在 Pingora Runtime,长连接持续)
        let store = match self.spec.build().await {
            Ok(s) => s,
            Err(e) => Self::fail_fast("构造配置仓库", e),
        };
        self.gateway.set_config_store(store.clone());

        // 2. 先订阅事件通道,再加载初始配置(顺序不可反,见头部注释)
        let mut rx = match store.subscribe().await {
            Ok(rx) => rx,
            Err(e) => Self::fail_fast("订阅配置事件", e),
        };

        // 3. 加载初始配置并 apply,Gateway 从空配置切换到真实配置。
        //    初始加载失败采用 fail-fast:直接退出,交由外部重启重试,
        //    避免网关以空配置静默运行(所有请求 404,比启动失败更危险)。
        let initial = match store.load_config().await {
            Ok(config) => config,
            Err(e) => Self::fail_fast("加载初始配置", e),
        };
        log::info!(
            "初始动态配置已就绪:routes={}, global_plugins={}, services={}",
            initial.routes.len(),
            initial.global_plugins.len(),
            initial.services.len()
        );
        self.gateway.apply_dynamic(initial).await;

        // 4. 持续消费变更事件。
        //    第一阶段:不关心具体哪条变了,收到任何事件(或 Lagged)统一 load_config + 全量重建,
        //    行为与原 watch 全量推送等价。第二阶段(可选)按事件类型增量重建。
        loop {
            tokio::select! {
                result = rx.recv() => {
                    match result {
                        Ok(_events) => {
                            // 运行期加载失败仅 log:保留旧配置继续服务,下一次事件仍可触发重试
                            match store.load_config().await {
                                Ok(config) => {
                                    log::info!(
                                        "收到动态配置变更事件:routes={}, global_plugins={}, services={},全量重建",
                                        config.routes.len(),
                                        config.global_plugins.len(),
                                        config.services.len()
                                    );
                                    self.gateway.apply_dynamic(config).await;
                                }
                                Err(e) => log::error!("加载配置失败,保留旧配置继续服务: {:?}", e),
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            // broadcast 缓冲溢出:早期事件已被覆盖,全量恢复即可。
                            // 恢复失败也只 log 不退出循环——退出会导致配置变更永远不再被应用且无告警。
                            log::warn!("配置事件落后 {} 批,全量恢复", n);
                            match store.load_config().await {
                                Ok(config) => self.gateway.apply_dynamic(config).await,
                                Err(e) => log::error!("Lagged 恢复时加载配置失败,保留旧配置继续服务: {:?}", e),
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            log::warn!("配置事件通道已关闭,监听服务退出");
                            break;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    log::info!("配置监听服务收到优雅停机信号,退出");
                    break;
                }
            }
        }
    }

    fn name(&self) -> &str {
        "ConfigStoreService"
    }
}
