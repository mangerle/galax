use std::sync::Arc;

use tokio::sync::broadcast;

use galax_common::DiscoveryConfig;
use galax_config::{ChangeMask, ConfigNotification, ConfigStore, DiscoveryDiff, DynamicConfigSpec};
use galax_core::Gateway;

/// 动态配置初始化句柄，供控制面循环消费事件。
pub(crate) struct ConfigStoreInit {
    pub(crate) store: Arc<dyn ConfigStore>,
    pub(crate) rx: broadcast::Receiver<ConfigNotification>,
}

fn fail_fast(stage: &str, e: anyhow::Error) -> ! {
    log::error!(
        "动态配置启动失败 (fail-fast，交由外部重启重试) [stage={}]: {:?}",
        stage,
        e
    );
    std::process::exit(1);
}

/// 在控制面启动阶段构造 [`ConfigStore`]、订阅变更事件、写入发现源种子并应用初始配置。
pub(crate) async fn init_config_store(
    gateway: &Arc<Gateway>,
    spec: &DynamicConfigSpec,
    startup_discovery: &[DiscoveryConfig],
) -> ConfigStoreInit {
    let store = match spec.build().await {
        Ok(s) => s,
        Err(e) => fail_fast("构造配置失败", e),
    };
    gateway.set_config_store(store.clone());

    if !startup_discovery.is_empty() {
        let mut seed = startup_discovery.to_vec();
        for src in &mut seed {
            src.ensure_id();
        }
        let seed_count = seed.len();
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
            fail_fast("写入 discovery 种子失败", e);
        }
        if seeded.load(std::sync::atomic::Ordering::Relaxed) {
            log::info!(
                "ConfigStore 无发现源，已将启动配置的 {} 个 discovery 源作为种子写入",
                seed_count
            );
        } else {
            log::info!("ConfigStore 已有发现源(并发写入),跳过启动配置的 discovery 种子");
        }
    }

    let rx = match store.subscribe().await {
        Ok(rx) => rx,
        Err(e) => fail_fast("订阅配置事件失败", e),
    };

    let initial = match store.load_config().await {
        Ok(config) => config,
        Err(e) => fail_fast("加载初始配置失败", e),
    };

    log::info!(
        "初始动态配置已就绪 [routes={}, global_plugins={}, services={}]",
        initial.routes.len(),
        initial.global_plugins.len(),
        initial.services.len()
    );
    if let Err(e) = gateway.apply_dynamic(initial).await {
        fail_fast("应用初始配置", e);
    }

    ConfigStoreInit { store, rx }
}

/// 持续消费配置变更事件并驱动网关增量或全量热更新。
pub(crate) async fn run_config_store_loop(gateway: Arc<Gateway>, init: ConfigStoreInit) {
    let ConfigStoreInit { store, mut rx } = init;
    let shutdown = gateway.shutdown_token();
    let mut retry_interval = tokio::time::interval(std::time::Duration::from_secs(5));
    retry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    retry_interval.tick().await;

    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok(notif) => {
                        log::info!(
                            "收到配置变更事件 [summary={}]，开始增量应用(零拷贝共享快照)",
                            notif.mask.summary()
                        );
                        gateway
                            .apply_config_events(notif.config, notif.mask, &notif.discovery)
                            .await;
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        log::warn!("配置事件落后 {} 批，尝试全量恢复", n);
                        match store.load_config().await {
                            Ok(config) => {
                                if let Err(e) = gateway.apply_dynamic(config).await {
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
                        log::warn!("配置事件通道已关闭，监听循环退出");
                        break;
                    }
                }
            }
            _ = retry_interval.tick() => {
                if gateway.has_pending_dirty() {
                    log::warn!("检测到配置重建脏维度，开始定时对账重试");
                    match store.load_config().await {
                        Ok(config) => {
                            gateway
                                .apply_config_events(
                                    Arc::new(config),
                                    ChangeMask::EMPTY,
                                    &DiscoveryDiff::default(),
                                )
                                .await;
                        }
                        Err(e) => {
                            log::warn!("配置重建重试读取权威快照失败，保留旧状态: {:?}", e);
                        }
                    }
                }
            }
            _ = shutdown.cancelled() => {
                log::info!("配置监听循环收到优雅停机信号，正在通知 ConfigStore 停止后台任务并退出");
                store.shutdown();
                break;
            }
        }
    }
}
