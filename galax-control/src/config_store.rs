use std::future::Future;
use std::sync::Arc;

use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use galax_config::{
    ChangeMask, ConfigNotification, ConfigStore, ConfigStoreHandle, DiscoveryDiff,
    DynamicConfigSpec,
};
use galax_model::DiscoveryConfig;
use galax_runtime_api::ControlPlaneRuntime;

/// 动态配置初始化句柄，供控制面循环消费事件。
pub(crate) struct ConfigStoreInit {
    pub(crate) store: Arc<dyn ConfigStore>,
    pub(crate) rx: broadcast::Receiver<ConfigNotification>,
}

/// 在控制面停机令牌取消时中止运行期配置重载或状态提交。
async fn cancellable_control<T, F>(shutdown: &CancellationToken, future: F) -> Option<T>
where
    F: Future<Output = T>,
{
    tokio::select! {
        result = future => Some(result),
        _ = shutdown.cancelled() => None,
    }
}

/// 在控制面停机令牌取消时中止启动阶段的外部 I/O 等待。
async fn cancellable_startup<T, F>(
    shutdown: &CancellationToken,
    stage: &str,
    future: F,
) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    tokio::select! {
        result = future => result,
        _ = shutdown.cancelled() => {
            anyhow::bail!("控制面启动阶段收到停机信号，已取消: {stage}")
        }
    }
}

/// 在控制面启动阶段构造 [`ConfigStore`]、订阅变更事件、写入发现源种子并应用初始配置。
pub(crate) async fn init_config_store(
    runtime: &dyn ControlPlaneRuntime,
    config_store_handle: &ConfigStoreHandle,
    spec: &DynamicConfigSpec,
    startup_discovery: &[DiscoveryConfig],
    shutdown: &CancellationToken,
) -> anyhow::Result<ConfigStoreInit> {
    let store = cancellable_startup(shutdown, "构造配置仓库", async {
        spec.build().await.map_err(anyhow::Error::from)
    })
    .await?;
    config_store_handle
        .install(store.clone())
        .map_err(anyhow::Error::from)?;

    if !startup_discovery.is_empty() {
        let mut seed = startup_discovery.to_vec();
        for src in &mut seed {
            src.ensure_id();
        }
        let seed_count = seed.len();
        let seeded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seeded_flag = seeded.clone();
        cancellable_startup(shutdown, "写入 discovery 种子", async {
            store
                .modify_all(Box::new(move |config| {
                    if config.discovery_sources.is_empty() {
                        config.discovery_sources = seed;
                        seeded_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(())
                }))
                .await
                .map_err(anyhow::Error::from)
        })
        .await?;
        if seeded.load(std::sync::atomic::Ordering::Relaxed) {
            log::info!(
                "ConfigStore 无发现源，已将启动配置的 {} 个 discovery 源作为种子写入",
                seed_count
            );
        } else {
            log::info!("ConfigStore 已有发现源(并发写入),跳过启动配置的 discovery 种子");
        }
    }

    let rx = cancellable_startup(shutdown, "订阅配置事件", async {
        store.subscribe().await.map_err(anyhow::Error::from)
    })
    .await?;
    let initial = cancellable_startup(shutdown, "加载初始配置", async {
        store.load_config().await.map_err(anyhow::Error::from)
    })
    .await?;

    log::info!(
        "初始动态配置已就绪 [routes={}, global_plugins={}, services={}]",
        initial.routes.len(),
        initial.global_plugins.len(),
        initial.services.len()
    );
    let initial_sequence = store.current_sequence();
    cancellable_startup(
        shutdown,
        "应用初始配置",
        runtime.apply_dynamic(initial.runtime_snapshot(), initial_sequence),
    )
    .await?;

    Ok(ConfigStoreInit { store, rx })
}

/// 持续消费配置变更事件并驱动网关增量或全量热更新。
pub(crate) async fn run_config_store_loop(
    runtime: Arc<dyn ControlPlaneRuntime>,
    init: ConfigStoreInit,
) {
    let ConfigStoreInit { store, mut rx } = init;
    let shutdown = runtime.shutdown_token();
    let mut retry_interval = tokio::time::interval(std::time::Duration::from_secs(5));
    retry_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    retry_interval.tick().await;

    loop {
        tokio::select! {
            result = rx.recv() => {
                match result {
                    Ok(notif) => {
                        log::info!(
                            "收到配置变更事件 [sequence={}, summary={}]，开始增量应用(零拷贝共享快照)",
                            notif.sequence,
                            notif.mask.summary()
                        );
                        if cancellable_control(
                            &shutdown,
                            runtime.apply_config_events(
                                notif.runtime(),
                                notif.mask,
                                &notif.discovery,
                                notif.sequence,
                            ),
                        )
                        .await
                        .is_none()
                        {
                            log::info!("配置事件应用期间收到优雅停机信号，终止热更新");
                            store.shutdown();
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        log::warn!("配置事件落后 {} 批，尝试全量恢复", n);
                        let loaded = cancellable_control(&shutdown, store.load_config()).await;
                        match loaded {
                            Some(Ok(config)) => {
                                if let Some(result) =
                                    cancellable_control(
                                        &shutdown,
                                        runtime.apply_dynamic(
                                            config.runtime_snapshot(),
                                            store.current_sequence(),
                                        ),
                                    )
                                    .await
                                    && let Err(e) = result
                                {
                                    log::error!(
                                        "订阅落后全量恢复失败，保留旧配置继续提供服务: {:?}",
                                        e
                                    );
                                }
                            }
                            Some(Err(e)) => log::error!(
                                "订阅落后恢复时加载配置失败，保留旧配置继续提供服务: {:?}",
                                e
                            ),
                            None => {
                                log::info!("订阅落后恢复期间收到优雅停机信号，终止恢复");
                                store.shutdown();
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        log::warn!("配置事件通道已关闭，监听循环退出");
                        break;
                    }
                }
            }
            _ = retry_interval.tick() => {
                if runtime.has_pending_dirty() {
                    log::warn!("检测到配置重建脏维度，开始定时对账重试");
                    match cancellable_control(&shutdown, store.load_config()).await {
                        Some(Ok(config)) => {
                            if cancellable_control(
                                &shutdown,
                                runtime.apply_config_events(
                                    config.runtime_snapshot(),
                                    ChangeMask::EMPTY,
                                    &DiscoveryDiff::default(),
                                    store.current_sequence(),
                                ),
                            )
                            .await
                            .is_none()
                            {
                                log::info!("配置重建重试期间收到优雅停机信号，终止重试");
                                store.shutdown();
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            log::warn!("配置重建重试读取权威快照失败，保留旧状态: {:?}", e);
                        }
                        None => {
                            log::info!("配置重建重试等待期间收到优雅停机信号，终止重试");
                            store.shutdown();
                            break;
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
