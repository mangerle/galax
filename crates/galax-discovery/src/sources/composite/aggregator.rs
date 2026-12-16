use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use arc_swap::ArcSwap;
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::client::{DiscoveryClient, InstanceSnapshot};
use crate::core::registry::SubscriptionRegistry;
use crate::metrics::DiscoveryMetrics;
use crate::{DiscoveryError, DiscoveryResult};
use galax_common::Jitter;

use super::CompositeDiscoveryClient;
use super::retry::{INSTANCE_FETCH_TIMEOUT, is_client_current};
use super::subscription::{ServiceWatchEntry, WatchSourceCmd};

enum SourceTaskOutput {
    Changed {
        cid: String,
        generation: u64,
        client: Arc<dyn DiscoveryClient>,
        rx: watch::Receiver<InstanceSnapshot>,
        changed: Result<(), watch::error::RecvError>,
    },
    Reconnected {
        cid: String,
        generation: u64,
        client: Arc<dyn DiscoveryClient>,
        delay: Duration,
        outcome: DiscoveryResult<watch::Receiver<InstanceSnapshot>>,
    },
}

type BoxedSourceFuture = Pin<Box<dyn Future<Output = SourceTaskOutput> + Send>>;

/// 聚合任务持有的活跃源指标守卫。
///
/// 任务正常退出、panic 或被 `abort` 时均由 `Drop` 清理 `watch_connected` 标签，
/// 不依赖每个退出分支手工删除，避免 abort 路径遗留高基数指标。
struct ActiveWatchGauges {
    metrics: Arc<DiscoveryMetrics>,
    service_name: String,
    generations: HashMap<String, u64>,
}

impl ActiveWatchGauges {
    fn new(metrics: Arc<DiscoveryMetrics>, service_name: String) -> Self {
        Self {
            metrics,
            service_name,
            generations: HashMap::new(),
        }
    }

    fn insert(&mut self, cid: String, generation: u64) {
        self.generations.insert(cid.clone(), generation);
        self.set_connected(&cid, true);
    }

    fn remove(&mut self, cid: &str) {
        if self.generations.remove(cid).is_some() {
            self.remove_label(cid);
        }
    }

    fn generation(&self, cid: &str) -> Option<u64> {
        self.generations.get(cid).copied()
    }

    fn set_connected(&self, cid: &str, connected: bool) {
        self.metrics
            .watch_connected
            .with_label_values(&[cid, &self.service_name])
            .set(if connected { 1 } else { 0 });
    }

    fn remove_label(&self, cid: &str) {
        let _ = self
            .metrics
            .watch_connected
            .remove_label_values(&[cid, &self.service_name]);
    }
}

impl Drop for ActiveWatchGauges {
    fn drop(&mut self) {
        for cid in self.generations.keys() {
            self.remove_label(cid);
        }
    }
}

fn next_changed_future(
    cid: String,
    generation: u64,
    client: Arc<dyn DiscoveryClient>,
    mut rx: watch::Receiver<InstanceSnapshot>,
) -> BoxedSourceFuture {
    Box::pin(async move {
        let changed = rx.changed().await;
        SourceTaskOutput::Changed {
            cid,
            generation,
            client,
            rx,
            changed,
        }
    })
}

fn next_reconnect_future(
    cid: String,
    generation: u64,
    client: Arc<dyn DiscoveryClient>,
    svc: String,
    delay: Duration,
) -> BoxedSourceFuture {
    Box::pin(async move {
        tokio::time::sleep(delay).await;
        let outcome =
            match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.watch_service(&svc)).await {
                Ok(res) => res,
                Err(_) => Err(DiscoveryError::timeout(
                    cid.clone(),
                    "watch 重连",
                    format!("操作超时({:?})", INSTANCE_FETCH_TIMEOUT),
                )),
            };
        SourceTaskOutput::Reconnected {
            cid,
            generation,
            client,
            delay,
            outcome,
        }
    })
}

/// 单服务聚合转发协程构造参数对象。
pub(crate) struct AggregatorTaskParams {
    pub clients_ref: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    pub subscriptions: Arc<SubscriptionRegistry<ServiceWatchEntry>>,
    pub shutdown: CancellationToken,
    pub service_name: String,
    pub entry: Arc<ServiceWatchEntry>,
    pub cmd_rx: mpsc::Receiver<WatchSourceCmd>,
    pub metrics: Arc<DiscoveryMetrics>,
}

/// 聚合任务退出守卫：任务异常退出（含 panic 或外部 abort）时取消并摘除订阅条目。
///
/// # 设计原理（Why）
/// 聚合条目的发送端由 `ServiceWatchEntry` 持有；只有聚合任务本身退出而没有外部清理时，
/// 条目会留在注册表中并保持通道打开，接收端永远收不到关闭信号且快照停止更新。
/// 将清理动作绑定到守卫析构，可覆盖 panic、abort 与意外提前返回等所有退出路径，
/// 使调用方能够依据通道关闭这一终态信号回收并重建订阅。停机令牌已取消时属于预期退出，
/// 仅回收条目而不输出异常错误日志。
struct AggregatorExitGuard {
    service_name: String,
    entry: Arc<ServiceWatchEntry>,
    subscriptions: Arc<SubscriptionRegistry<ServiceWatchEntry>>,
    shutdown: CancellationToken,
}

impl Drop for AggregatorExitGuard {
    fn drop(&mut self) {
        let was_cancelled = self.entry.cancelled.swap(true, Ordering::AcqRel);
        let still_registered = self
            .subscriptions
            .remove_current(&self.service_name, &self.entry)
            .is_some();
        if still_registered && !was_cancelled && !self.shutdown.is_cancelled() {
            log::error!(
                "服务 [{}] 的聚合 watch 转发任务异常退出，已取消并回收订阅条目以关闭订阅通道",
                self.service_name
            );
        }
    }
}

/// 单服务聚合转发协程：以每服务 1 个协程同时承担全部子源的 watch 推送、断线重连与零接收端自动回收，
/// 彻底消除每服务独立的清理监控协程与 `M×N` 转发协程膨胀。
pub(crate) fn spawn_service_aggregator_task(
    params: AggregatorTaskParams,
) -> tokio::task::JoinHandle<()> {
    let AggregatorTaskParams {
        clients_ref,
        subscriptions,
        shutdown,
        service_name: svc,
        entry,
        mut cmd_rx,
        metrics,
    } = params;

    let exit_guard = AggregatorExitGuard {
        service_name: svc.clone(),
        entry: entry.clone(),
        subscriptions: subscriptions.clone(),
        shutdown: shutdown.clone(),
    };
    tokio::spawn(async move {
        let _exit_guard = exit_guard;
        let mut gauges = ActiveWatchGauges::new(metrics.clone(), svc.clone());
        let mut next_gen: u64 = 0;
        let mut reconnect_jitter = Jitter::from_entropy();
        let mut futs: FuturesUnordered<BoxedSourceFuture> = FuturesUnordered::new();
        let mut cleanup_armed = entry.is_cleanup_armed();

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    break;
                }
                _ = entry.notified_cleanup(), if !cleanup_armed => {
                    cleanup_armed = true;
                }
                _ = entry.tx.closed(), if cleanup_armed => {
                    if let Some(removed) = subscriptions.remove_if_idle(&svc, &entry) {
                        removed.cancelled.store(true, Ordering::Release);
                        let applicable: Vec<Arc<dyn DiscoveryClient>> = clients_ref
                            .load()
                            .iter()
                            .filter(|client| client.supports_service(&svc))
                            .cloned()
                            .collect();
                        let _ = CompositeDiscoveryClient::fanout_with_timeout(&applicable, |client| {
                            let svc = svc.clone();
                            async move { client.unwatch_service(&svc).await }
                        })
                        .await;
                        log::debug!("聚合服务 [{}] 的最后接收端已释放，订阅资源已回收", svc);
                        break;
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(WatchSourceCmd::Add { cid, client, rx }) => {
                            next_gen = next_gen.saturating_add(1);
                            gauges.insert(cid.clone(), next_gen);
                            futs.push(next_changed_future(cid, next_gen, client, rx));
                        }
                        Some(WatchSourceCmd::Remove { cid }) => {
                            gauges.remove(&cid);
                        }
                        None => break,
                    }
                }
                Some(ev) = futs.next(), if !futs.is_empty() => {
                    match ev {
                        SourceTaskOutput::Changed { cid, generation, client, rx, changed } => {
                            if gauges.generation(&cid) != Some(generation) {
                                continue;
                            }
                            if entry.cancelled.load(Ordering::Acquire) || !is_client_current(&clients_ref, &client) {
                                gauges.remove(&cid);
                                continue;
                            }
                            if changed.is_ok() {
                                let snap = rx.borrow().clone();
                                entry.insert_snapshot(cid.clone(), snap);
                                entry.publish();
                                futs.push(next_changed_future(cid, generation, client, rx));
                            } else {
                                gauges.set_connected(&cid, false);
                                log::warn!(
                                    "服务发现客户端 [id={}] 的服务 [{}] watch 已断开，开始自动重连",
                                    cid, svc
                                );
                                metrics.watch_reconnects.inc();
                                let delay = Duration::from_secs(1)
                                    + Duration::from_millis(reconnect_jitter.next_ms(500));
                                futs.push(next_reconnect_future(cid, generation, client, svc.clone(), delay));
                            }
                        }
                        SourceTaskOutput::Reconnected { cid, generation, client, delay, outcome } => {
                            if gauges.generation(&cid) != Some(generation) {
                                continue;
                            }
                            if entry.cancelled.load(Ordering::Acquire) || !is_client_current(&clients_ref, &client) {
                                gauges.remove(&cid);
                                continue;
                            }
                            match outcome {
                                Ok(mut new_rx) => {
                                    let snap = new_rx.borrow_and_update().clone();
                                    entry.insert_snapshot(cid.clone(), snap);
                                    entry.publish();
                                    gauges.set_connected(&cid, true);
                                    log::info!("服务发现客户端 [id={}] 的服务 [{}] watch 已恢复", cid, svc);
                                    futs.push(next_changed_future(cid, generation, client, new_rx));
                                }
                                Err(e) => {
                                    metrics.watch_reconnect_failures.inc();
                                    log::warn!(
                                        "服务发现客户端 [id={}] 的服务 [{}] watch 重连失败，{} 秒后重试: {:?}",
                                        cid, svc, delay.as_secs(), e
                                    );
                                    let next_delay = (delay * 2).min(Duration::from_secs(30))
                                        + Duration::from_millis(reconnect_jitter.next_ms(500));
                                    metrics.watch_reconnects.inc();
                                    futs.push(next_reconnect_future(cid, generation, client, svc.clone(), next_delay));
                                }
                            }
                        }
                    }
                }
            }
        }
        log::debug!("服务 [{}] 聚合 watch 转发任务已退出", svc);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected_series(metrics: &DiscoveryMetrics) -> usize {
        metrics
            .gather()
            .iter()
            .filter(|family| family.get_name() == "galax_discovery_watch_connected")
            .map(|family| family.get_metric().len())
            .sum()
    }

    #[test]
    fn active_watch_gauges_remove_labels_on_drop() {
        let metrics = Arc::new(DiscoveryMetrics::default());
        {
            let mut gauges = ActiveWatchGauges::new(metrics.clone(), "svc".to_string());
            gauges.insert("source".to_string(), 1);
            assert_eq!(connected_series(&metrics), 1);
        }
        assert_eq!(connected_series(&metrics), 0, "任务退出后不得遗留指标标签");
    }

    #[test]
    fn active_watch_gauges_remove_label_explicitly() {
        let metrics = Arc::new(DiscoveryMetrics::default());
        let mut gauges = ActiveWatchGauges::new(metrics.clone(), "svc".to_string());
        gauges.insert("source".to_string(), 1);
        gauges.remove("source");
        assert_eq!(connected_series(&metrics), 0);
    }
}
