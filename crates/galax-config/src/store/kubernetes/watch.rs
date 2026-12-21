//! Kubernetes Gateway API 流式 Watch 增量变更源（独立分资源 Watch + 有界防抖 + 独立 Lease 续约）。
//!
//! # 设计原理（Why）
//! - 全部 7 类资源各自在独立协程中维持长连接 Watch，彻底消除 `select!` 分支互相取消重连风暴；
//! - `Idle` 仅更新 `resourceVersion`，绝不触发全量重拉与无效 Status 刷新；
//! - Leader Lease 续约按 `LEASE_RENEW_INTERVAL`（5s）独立于 Watch 超时（60s）运行，
//!   杜绝空闲期间 15s 租约必然过期抢主；Status 回写脱离 `load_config` 关键路径。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use galax_common::sleep_or_shutdown;
use galax_k8s_client::K8sWatchOutcome;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::store::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
use crate::store::contracts::{ConfigBackend, ConfigStoreResult, RetryBackoff};

use super::store::{KubernetesGatewayStore, WatchedResource};

/// 单次 K8s Watch 请求服务端超时时间（秒）。
const WATCH_TIMEOUT_SECS: u64 = 60;
/// 突发变更防抖合并窗口（合并同批多资源变更事件为单次重编译）。
const RECONCILE_DEBOUNCE: Duration = Duration::from_millis(100);
/// Leader Lease 独立续约间隔（显著低于 15s 默认租约有效期）。
const LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(5);
/// 有界重编译通知通道容量（满时丢弃重复唤醒信号，背压策略显式可控）。
const NOTIFY_CHANNEL_CAPACITY: usize = 16;
/// 失败重连退避下限与上限。
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// 基于 Kubernetes `?watch=true&resourceVersion=...` 的实时变更源。
pub struct KubernetesWatchSource {
    store: Arc<KubernetesGatewayStore>,
    fallback_interval: Duration,
}

impl KubernetesWatchSource {
    pub fn new(store: Arc<KubernetesGatewayStore>, fallback_interval: Duration) -> Self {
        Self {
            store,
            fallback_interval: fallback_interval.max(Duration::from_millis(50)),
        }
    }
}

/// 单个资源类型的常驻独立 Watch 循环。
async fn run_resource_watch_loop(
    store: Arc<KubernetesGatewayStore>,
    resource: WatchedResource,
    fallback_interval: Duration,
    notify_tx: mpsc::Sender<WatchedResource>,
    shutdown: CancellationToken,
) {
    let label = resource.label();
    let mut backoff = RetryBackoff::new(BACKOFF_MIN, BACKOFF_MAX, 500);
    let mut rv = store.latest_rv(resource);

    loop {
        if shutdown.is_cancelled() {
            break;
        }
        let outcome = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            res = store.watch_resource_stream(resource, &rv, WATCH_TIMEOUT_SECS, |new_rv| {
                if let Some(next_rv) = new_rv {
                    store.update_rv(resource, next_rv.to_string());
                }
                log::debug!("Kubernetes {label} Watch 收到变更事件，已入队防抖对账");
                let _ = notify_tx.try_send(resource);
            }) => res,
        };

        match outcome {
            Ok(K8sWatchOutcome::Changed { resource_version }) => {
                backoff.reset();
                if let Some(new_rv) = resource_version {
                    store.update_rv(resource, new_rv.clone());
                    rv = new_rv;
                } else {
                    rv = store.latest_rv(resource);
                }
            }
            Ok(K8sWatchOutcome::Expired) => {
                backoff.reset();
                rv.clear();
                log::info!(
                    "Kubernetes {label} Watch resourceVersion 已过期 (410 Gone)，触发全量重新 List 对账"
                );
                let _ = notify_tx.try_send(resource);
                if !sleep_or_shutdown(&shutdown, RECONCILE_DEBOUNCE).await {
                    break;
                }
                rv = store.latest_rv(resource);
            }
            Ok(K8sWatchOutcome::Idle { resource_version }) => {
                backoff.reset();
                if let Some(new_rv) = resource_version {
                    store.update_rv(resource, new_rv.clone());
                    rv = new_rv;
                }
            }
            Err(err) => {
                let is_core = matches!(
                    resource,
                    WatchedResource::Gateway | WatchedResource::HttpRoute
                );
                let delay = if err.is_not_found() {
                    backoff.reset();
                    if is_core {
                        fallback_interval
                    } else {
                        // 可选 CRD 未安装时降低轮询频率，避免无谓重连
                        fallback_interval.max(Duration::from_secs(30))
                    }
                } else {
                    backoff.next_delay().max(fallback_interval)
                };
                log::debug!(
                    "Kubernetes {label} Watch 异常，将在 {:?} 后重试: {err}",
                    delay
                );
                if !sleep_or_shutdown(&shutdown, delay).await {
                    break;
                }
                if is_core && err.is_not_found() {
                    // 核心资源 Watch 端点返回 404 时降级为周期性 List 轮询对账
                    let _ = notify_tx.try_send(resource);
                }
                rv = store.latest_rv(resource);
            }
        }
    }
}

/// 独立的 Leader Lease 续约循环（严禁在其中执行 Status 回写，保障 5s 续约周期稳定）。
async fn run_lease_renew_loop(store: Arc<KubernetesGatewayStore>, shutdown: CancellationToken) {
    let mut ticker = tokio::time::interval(LEASE_RENEW_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            _ = ticker.tick() => {
                store.renew_lease_only().await;
            }
        }
    }
}

/// 独立的 Gateway API Status 有限并发回写循环（与 Lease 续约和主 Watch 对账彻底解耦）。
async fn run_status_reconcile_loop(
    store: Arc<KubernetesGatewayStore>,
    shutdown: CancellationToken,
) {
    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            () = store.wait_status_notify() => {
                store.drain_pending_status_if_leader().await;
            }
        }
    }
}

#[async_trait]
impl ConfigChangeSource for KubernetesWatchSource {
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
        let store = Arc::clone(&self.store);
        let fallback_interval = self.fallback_interval;
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();

        let handle = tokio::spawn(async move {
            let (notify_tx, mut notify_rx) = mpsc::channel(NOTIFY_CHANNEL_CAPACITY);
            let mut workers = JoinSet::new();

            for resource in WatchedResource::ALL {
                workers.spawn(run_resource_watch_loop(
                    Arc::clone(&store),
                    resource,
                    fallback_interval,
                    notify_tx.clone(),
                    task_shutdown.clone(),
                ));
            }
            workers.spawn(run_lease_renew_loop(
                Arc::clone(&store),
                task_shutdown.clone(),
            ));
            workers.spawn(run_status_reconcile_loop(
                Arc::clone(&store),
                task_shutdown.clone(),
            ));
            drop(notify_tx);

            loop {
                let first_event = tokio::select! {
                    biased;
                    () = task_shutdown.cancelled() => break,
                    ev = notify_rx.recv() => ev,
                };
                if first_event.is_none() {
                    break;
                }

                // 防抖合并同批突发多资源变更，随后执行单次全量 List 对账与增量发布
                if !sleep_or_shutdown(&task_shutdown, RECONCILE_DEBOUNCE).await {
                    break;
                }
                while notify_rx.try_recv().is_ok() {}

                let prev_fp = store.last_fingerprint();
                match store.load_config().await {
                    Ok(versioned) => {
                        if store.last_fingerprint() != prev_fp {
                            emitter.emit_versioned(versioned);
                            store.notify_status_worker();
                        }
                    }
                    Err(err) => {
                        log::warn!("Kubernetes Gateway API 变更对账拉取失败，保留旧快照: {err}");
                    }
                }
            }

            task_shutdown.cancel();
            while let Some(res) = workers.join_next().await {
                if let Err(err) = res
                    && err.is_panic()
                {
                    log::error!("Kubernetes Gateway API 后台监听任务发生 panic: {err}");
                }
            }
            log::info!("Kubernetes Gateway API Watch 与 Lease 协调循环已平滑退出");
        });

        Ok(ChangeSubscription::new(
            "k8s-gateway-watch",
            shutdown,
            handle,
        ))
    }
}
