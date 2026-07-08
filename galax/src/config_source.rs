use std::sync::Arc;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;

use galax_config::DynamicConfigSpec;
use galax_core::Gateway;

/// 动态配置源后台服务。
///
/// 在 Pingora Runtime 内完成 [`DynamicConfigSpec`] → [`ConfigSource`](galax_config::ConfigSource)
/// 的构造、初始配置加载与变更监听消费。客户端(Nacos 等)的长连接由 Pingora Runtime
/// 持续驱动,避免在临时 Runtime 构造后因 Runtime 销毁导致长连接断开。
///
/// Gateway 以空配置启动,本服务 apply 初始配置后开始接受流量
/// (空窗口期内请求 404,无路由匹配不碰 lb,链路成立)。
///
/// 从构造到消费一体内聚,不再需要外部预先 build + watch + 注入 rx。
///
/// **启动失败语义(fail-fast)**:构造配置源、加载初始配置、注册监听任一步失败,
/// 直接 `exit(1)` 退出进程,交由上层(supervisor / systemd / k8s)重启重试。
/// Pingora 的 `Service::start_service` 返回 `()` 不会让 `run_forever` 整体退出——
/// 单纯 `return` 会导致网关以空配置静默对外吐 404,正是本设计要避免的
/// 「比启动失败更危险」的状态。运行期(watch 推送)解析失败仍仅 log 不退出,
/// 网关保留旧配置继续服务流量。
pub struct ConfigSourceService {
    gateway: Arc<Gateway>,
    spec: DynamicConfigSpec,
}

impl ConfigSourceService {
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
            "动态配置源启动失败(fail-fast,交由外部重启重试) [{}]: {:?}",
            stage,
            e
        );
        std::process::exit(1);
    }
}

#[async_trait]
impl Service for ConfigSourceService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("动态配置源服务已启动");

        // 1. 构造 ConfigSource(在 Pingora Runtime,长连接持续)
        let source = match self.spec.build().await {
            Ok(s) => s,
            Err(e) => Self::fail_fast("构造配置源", e),
        };
        self.gateway.set_config_source(source.clone());

        // 2. 加载初始配置并 apply,Gateway 从空配置切换到真实配置。
        //    初始加载失败采用 fail-fast:直接退出,交由外部重启重试,
        //    避免网关以空配置静默运行(所有请求 404,比启动失败更危险)。
        let initial = match source.load_config().await {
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

        // 3. 启动变更监听并持续消费
        let mut rx = match source.watch().await {
            Ok(rx) => rx,
            Err(e) => Self::fail_fast("启动监听", e),
        };

        // 4. 持续消费变更推送。
        //    watch channel 语义:changed() 通知「有新值」,borrow() 拿当前最新一份,
        //    天然跳过中间过期值,慢消费者不会逐个 apply 历史快照。
        loop {
            tokio::select! {
                res = rx.changed() => {
                    match res {
                        Ok(()) => {
                            let config = rx.borrow().clone();
                            log::info!(
                                "收到动态配置推送:routes={}, global_plugins={}, services={}",
                                config.routes.len(),
                                config.global_plugins.len(),
                                config.services.len()
                            );
                            self.gateway.apply_dynamic(config).await;
                        }
                        Err(_) => {
                            log::warn!("动态配置推送通道被关闭,监听服务退出");
                            break;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    log::info!("动态配置监听服务收到优雅停机信号,退出");
                    break;
                }
            }
        }
    }

    fn name(&self) -> &str {
        "ConfigSourceService"
    }
}
