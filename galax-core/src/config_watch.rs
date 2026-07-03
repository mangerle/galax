use std::sync::Arc;

use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::Service;
use tokio::sync::mpsc::Receiver;

use galax_config_source::DynamicConfig;

use crate::engine::Gateway;

/// 动态配置监听后台服务。
///
/// 持有 [`Receiver<DynamicConfig>`] 持续消费,
/// 每收到一份配置即调用 [`Gateway::apply_dynamic`] 完成 LB 策略热切换
/// + 路由/插件原子重建。收到停机信号或通道关闭时优雅退出。
///
/// 该服务**不**自己管理 [`ConfigSource`](galax_config_source::ConfigSource)
/// 实例或后台监听线程——这些都封死在 source 实现内部,
/// 启动顺序由 `main.rs` 在构造 Service 之前完成。
pub struct ConfigWatchService {
    gateway: Arc<Gateway>,
    /// 由外部预先创建的接收端,配对 [`ConfigSource::watch`](galax_config_source::ConfigSource::watch) 的返回。
    /// 使用 `Option` 便于在 [`Service::start_service`] 内 take 出去消费。
    rx: Option<Receiver<DynamicConfig>>,
}

impl ConfigWatchService {
    pub fn new(gateway: Arc<Gateway>, rx: Receiver<DynamicConfig>) -> Self {
        Self { gateway, rx: Some(rx) }
    }
}

#[async_trait]
impl Service for ConfigWatchService {
    async fn start_service(
        &mut self,
        #[cfg(unix)] _fds: Option<pingora::server::ListenFds>,
        mut shutdown: ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        // 拿到接收端;若外部调用者未正确注入,直接退出并记录错误
        let mut rx = match self.rx.take() {
            Some(rx) => rx,
            None => {
                log::error!("ConfigWatchService 缺少接收端,监听未启动");
                return;
            }
        };

        log::info!("动态配置监听服务已启动");

        loop {
            tokio::select! {
                maybe = rx.recv() => {
                    match maybe {
                        Some(config) => {
                            log::info!(
                                "收到动态配置推送:routes={}, global_plugins={}, services={}",
                                config.routes.len(),
                                config.global_plugins.len(),
                                config.services.len(),
                            );
                            self.gateway.apply_dynamic(config).await;
                        }
                        None => {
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
        "ConfigWatchService"
    }
}
