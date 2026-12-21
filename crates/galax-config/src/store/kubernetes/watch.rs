//! Kubernetes Gateway API 流式 Watch 增量变更源（支持 410 Gone 自动重新 List 与退避兜底）。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use galax_common::k8s::K8sWatchOutcome;
use galax_common::sleep_or_shutdown;
use tokio_util::sync::CancellationToken;

use crate::store::change::{ChangeEmitter, ChangeSubscription, ConfigChangeSource};
use crate::store::contracts::{ConfigBackend, ConfigStoreResult, RetryBackoff};

use super::store::KubernetesGatewayStore;

/// 单次 K8s Watch 请求服务端超时时间（秒）。
const WATCH_TIMEOUT_SECS: u64 = 60;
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

#[async_trait]
impl ConfigChangeSource for KubernetesWatchSource {
    async fn start(&self, emitter: ChangeEmitter) -> ConfigStoreResult<ChangeSubscription> {
        let store = Arc::clone(&self.store);
        let fallback_interval = self.fallback_interval;
        let shutdown = CancellationToken::new();
        let task_shutdown = shutdown.clone();

        let handle = tokio::spawn(async move {
            let mut backoff = RetryBackoff::new(BACKOFF_MIN, BACKOFF_MAX, 500);
            let mut gw_rv = store.latest_gateway_rv();
            let mut hr_rv = store.latest_httproute_rv();
            let mut secret_rv = store.latest_secret_rv();

            loop {
                if task_shutdown.is_cancelled() {
                    break;
                }

                // 并发监听 Gateway、HTTPRoute 与 TLS Secret 的 K8s Watch 流，任一变更立即唤醒重编译
                let watch_step = tokio::select! {
                    biased;
                    () = task_shutdown.cancelled() => break,
                    res = store.watch_gateways(&gw_rv, WATCH_TIMEOUT_SECS) => ("Gateway", res),
                    res = store.watch_httproutes(&hr_rv, WATCH_TIMEOUT_SECS) => ("HTTPRoute", res),
                    res = store.watch_secrets(&secret_rv, WATCH_TIMEOUT_SECS) => ("Secret", res),
                };

                match watch_step {
                    (label, Ok(K8sWatchOutcome::Changed { .. })) => {
                        backoff.reset();
                        log::debug!("Kubernetes {label} Watch 收到变更事件，立即触发增量重编译");
                        if let Ok(versioned) = store.load_config().await {
                            gw_rv = store.latest_gateway_rv();
                            hr_rv = store.latest_httproute_rv();
                            secret_rv = store.latest_secret_rv();
                            emitter.emit_versioned(versioned);
                        }
                    }
                    (label, Ok(K8sWatchOutcome::Expired)) => {
                        backoff.reset();
                        log::info!(
                            "Kubernetes {label} Watch resourceVersion 已过期 (410 Gone)，自动重新 List 对账"
                        );
                        if let Ok(versioned) = store.load_config().await {
                            gw_rv = store.latest_gateway_rv();
                            hr_rv = store.latest_httproute_rv();
                            secret_rv = store.latest_secret_rv();
                            emitter.emit_versioned(versioned);
                        }
                    }
                    (_label, Ok(K8sWatchOutcome::Idle { .. })) => {
                        backoff.reset();
                        if let Ok(versioned) = store.load_config().await {
                            gw_rv = store.latest_gateway_rv();
                            hr_rv = store.latest_httproute_rv();
                            secret_rv = store.latest_secret_rv();
                            emitter.emit_versioned(versioned);
                        }
                    }
                    (label, Err(err)) => {
                        let delay = if err.is_not_found() {
                            backoff.reset();
                            fallback_interval
                        } else {
                            backoff.next_delay().max(fallback_interval)
                        };
                        log::debug!(
                            "Kubernetes {label} Watch 降级对账，将在 {:?} 后重试: {err}",
                            delay
                        );
                        if !sleep_or_shutdown(&task_shutdown, delay).await {
                            break;
                        }
                        if let Ok(versioned) = store.load_config().await {
                            gw_rv = store.latest_gateway_rv();
                            hr_rv = store.latest_httproute_rv();
                            secret_rv = store.latest_secret_rv();
                            emitter.emit_versioned(versioned);
                        }
                    }
                }
            }
            log::info!("Kubernetes Gateway API Watch 监听循环已平滑退出");
        });

        Ok(ChangeSubscription::new(
            "k8s-gateway-watch",
            shutdown,
            handle,
        ))
    }
}
