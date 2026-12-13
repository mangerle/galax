mod client_impl;
pub mod retry;
pub mod subscription;

#[cfg(test)]
mod tests;

pub(crate) use retry::*;
pub(crate) use subscription::*;

use crate::client::{DiscoveryClient, InstanceSnapshot};
use crate::metrics::DiscoveryMetrics;
use crate::{DiscoveryError, DiscoveryResult};
use arc_swap::ArcSwap;
use futures::future::join_all;
use futures::stream::{FuturesUnordered, StreamExt};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const DISPOSE_TIMEOUT: Duration = Duration::from_secs(5);

type SubscriptionCell = Arc<tokio::sync::OnceCell<Arc<ServiceWatchEntry>>>;
type SubscriptionMap = HashMap<String, SubscriptionCell>;

/// 复合服务发现客户端，支持本地静态配置、Nacos、DNS、Eureka 等多源并存与按配置序优先级合并。
///
/// 通过 `watch` 通道聚合多源实例变更，消除回调函数重入、引用循环与 `retired` 双表状态机。
pub struct CompositeDiscoveryClient {
    /// 当前复合发现客户端的独立指标。
    metrics: Arc<DiscoveryMetrics>,
    clients: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    /// 串行化 `clients` 与 `subscriptions` 的同步状态变更，不跨 `.await` 持有。
    client_write_lock: Mutex<()>,
    /// 已建立聚合 watch 的服务: service_name -> OnceCell<Arc<ServiceWatchEntry>>，防止并发首拉拿到空快照。
    subscriptions: Arc<Mutex<SubscriptionMap>>,
    /// 收编首拉重试与订阅自动清理后台任务，Drop 或 dispose 时统一取消并中止。
    retry_tasks: Mutex<JoinSet<()>>,
    /// 复合客户端优雅停机取消令牌。
    shutdown_token: CancellationToken,
    /// 发现源或实例集合变化通知器，用于即时唤醒动态路由循环。
    service_change_notify: Arc<Notify>,
}

impl Drop for CompositeDiscoveryClient {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        self.retry_tasks.lock().abort_all();
        for cell in self.subscriptions.lock().values() {
            if let Some(entry) = cell.get() {
                entry.cancelled.store(true, Ordering::Release);
                entry.abort_aggregator();
            }
        }
    }
}

impl CompositeDiscoveryClient {
    /// 构造复合服务发现客户端。
    pub fn new(clients: Vec<Arc<dyn DiscoveryClient>>) -> Self {
        Self::with_metrics(clients, Arc::new(DiscoveryMetrics::default()))
    }

    /// 使用显式实例指标创建复合发现客户端。
    pub fn with_metrics(
        clients: Vec<Arc<dyn DiscoveryClient>>,
        metrics: Arc<DiscoveryMetrics>,
    ) -> Self {
        Self {
            metrics,
            clients: Arc::new(ArcSwap::new(Arc::new(clients))),
            client_write_lock: Mutex::new(()),
            subscriptions: Arc::new(Mutex::new(HashMap::new())),
            retry_tasks: Mutex::new(JoinSet::new()),
            shutdown_token: CancellationToken::new(),
            service_change_notify: Arc::new(Notify::new()),
        }
    }

    /// 返回当前实例的服务发现指标快照。
    pub fn metrics(&self) -> Arc<DiscoveryMetrics> {
        self.metrics.clone()
    }

    /// 返回服务集合变更唤醒句柄，供控制面动态路由循环监听以消除盲目轮询延迟。
    pub fn service_change_notifier(&self) -> Arc<Notify> {
        self.service_change_notify.clone()
    }

    /// 返回当前所有子客户端的 id 列表。
    pub fn client_ids(&self) -> Vec<String> {
        self.clients
            .load()
            .iter()
            .map(|c| c.client_id().to_string())
            .collect()
    }

    /// 运行期新增或替换同 id 子客户端，并同步接入所有适用服务的现有 watch 聚合流。
    pub async fn add_client(&self, client: Arc<dyn DiscoveryClient>) {
        let cid = client.client_id().to_string();
        let (replaced, subscriptions) = {
            let _write_guard = self.client_write_lock.lock();
            let replaced = self
                .clients
                .load()
                .iter()
                .find(|c| c.client_id() == cid)
                .cloned();

            self.clients.rcu(|existing| {
                let mut next: Vec<Arc<dyn DiscoveryClient>> = (**existing).clone();
                if let Some(pos) = next.iter().position(|c| c.client_id() == cid) {
                    next[pos] = client.clone();
                } else {
                    next.push(client.clone());
                }
                Arc::new(next)
            });

            let subscriptions: Vec<(String, Arc<ServiceWatchEntry>)> = self
                .subscriptions
                .lock()
                .iter()
                .filter_map(|(k, cell)| cell.get().map(|v| (k.clone(), v.clone())))
                .collect();
            (replaced, subscriptions)
        };

        if let Some(old) = replaced {
            for (_, entry) in &subscriptions {
                entry.remove_source_forwarder(&cid);
                entry.remove_cached_snapshot(&cid);
            }
            if let Err(e) = tokio::time::timeout(DISPOSE_TIMEOUT, old.dispose()).await {
                log::warn!("服务发现客户端 [id={}] 替换前销毁超时: {:?}", cid, e);
            }
        }

        for (svc, entry) in subscriptions {
            if !client.supports_service(&svc) {
                continue;
            }
            entry.ensure_order(&cid);
            let _ = self.register_one_source(&client, &svc, &entry).await;
            entry.publish();
        }
        self.service_change_notify.notify_one();
    }

    /// 运行期按 id 移除子客户端，中止相关转发任务、清理缓存并销毁子客户端资源。
    pub async fn remove_client(&self, id: &str) -> bool {
        let (target, subscriptions) = {
            let _write_guard = self.client_write_lock.lock();
            let target = self
                .clients
                .load()
                .iter()
                .find(|c| c.client_id() == id)
                .cloned();
            let Some(target) = target else {
                return false;
            };

            self.clients.rcu(|existing| {
                let next: Vec<Arc<dyn DiscoveryClient>> = (*existing)
                    .iter()
                    .filter(|c| c.client_id() != id)
                    .cloned()
                    .collect();
                Arc::new(next)
            });

            let subscriptions: Vec<Arc<ServiceWatchEntry>> = self
                .subscriptions
                .lock()
                .values()
                .filter_map(|cell| cell.get().cloned())
                .collect();
            (target, subscriptions)
        };
        for entry in subscriptions {
            entry.remove_source_forwarder(id);
            if entry.remove_source(id) {
                entry.publish();
            }
        }

        match tokio::time::timeout(DISPOSE_TIMEOUT, target.dispose()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::warn!("服务发现客户端 [id={}] 销毁失败: {:?}", id, e),
            Err(_) => log::warn!("服务发现客户端 [id={}] 销毁超时", id),
        }

        self.service_change_notify.notify_one();
        true
    }

    /// 按子客户端粒度并发拉取服务名列表（容错隔离）。
    pub async fn get_services_by_source(&self) -> Vec<(String, DiscoveryResult<Vec<String>>)> {
        let clients = self.clients.load_full();
        Self::fanout_with_timeout(&clients, |c| async move { c.get_services().await })
            .await
            .into_iter()
            .map(|(c, outcome)| (c.client_id().to_string(), outcome))
            .collect()
    }

    /// 对给定子客户端列表并发执行异步拉取并统一施加 `INSTANCE_FETCH_TIMEOUT` 超时保护。
    async fn fanout_with_timeout<T, F, Fut>(
        clients: &[Arc<dyn DiscoveryClient>],
        op: F,
    ) -> Vec<(Arc<dyn DiscoveryClient>, DiscoveryResult<T>)>
    where
        F: Fn(Arc<dyn DiscoveryClient>) -> Fut,
        Fut: Future<Output = DiscoveryResult<T>>,
    {
        if clients.is_empty() {
            return Vec::new();
        }
        let futures = clients.iter().cloned().map(|client| {
            let fut = op(client.clone());
            async move {
                let outcome = match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, fut).await {
                    Ok(res) => res,
                    Err(_) => Err(DiscoveryError::OperationFailed {
                        source_id: client.client_id().to_string(),
                        operation: "执行发现操作".to_string(),
                        details: format!("操作超时({:?})", INSTANCE_FETCH_TIMEOUT),
                    }),
                };
                (client, outcome)
            }
        });
        join_all(futures).await
    }

    /// 为单个适用子源建立单次 `watch_service` 订阅（复用其预置初始快照，消除多余 `get_instances` 调用）并启动转发任务。
    ///
    /// 返回是否成功完成初始拉取或订阅（任一成功即返回 `true`，失败时已自动派发后台首拉重试）。
    async fn register_one_source(
        &self,
        client: &Arc<dyn DiscoveryClient>,
        service_name: &str,
        entry: &Arc<ServiceWatchEntry>,
    ) -> bool {
        let cid = client.client_id().to_string();
        let watch_res =
            tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.watch_service(service_name)).await;
        let mut rx = match watch_res {
            Ok(Ok(rx)) => rx,
            Ok(Err(e)) => {
                log::warn!(
                    "子服务发现客户端 {} [id={}] 监听服务 [{}] 失败: {:?}，转入后台重试",
                    client.client_name(),
                    cid,
                    service_name,
                    e
                );
                spawn_initial_fetch_retry(
                    &self.retry_tasks,
                    InitialFetchRetryParams {
                        client: client.clone(),
                        clients_ref: self.clients.clone(),
                        service_name: service_name.to_string(),
                        entry: entry.clone(),
                        cancelled: entry.cancelled.clone(),
                        shutdown_token: self.shutdown_token.clone(),
                    },
                );
                return false;
            }
            Err(_) => {
                log::warn!(
                    "子服务发现客户端 {} [id={}] 监听服务 [{}] 超时({:?})，转入后台重试",
                    client.client_name(),
                    cid,
                    service_name,
                    INSTANCE_FETCH_TIMEOUT
                );
                spawn_initial_fetch_retry(
                    &self.retry_tasks,
                    InitialFetchRetryParams {
                        client: client.clone(),
                        clients_ref: self.clients.clone(),
                        service_name: service_name.to_string(),
                        entry: entry.clone(),
                        cancelled: entry.cancelled.clone(),
                        shutdown_token: self.shutdown_token.clone(),
                    },
                );
                return false;
            }
        };

        // 异步订阅返回后复查子源是否仍有效，防止与 remove_client/replace 竞态导致已删源实例回写残留
        if !is_client_current(&self.clients, client) || entry.cancelled.load(Ordering::Acquire) {
            return true;
        }

        let snapshot = rx.borrow_and_update().clone();
        entry.insert_snapshot(cid.clone(), snapshot);
        entry.push_source(cid, client.clone(), rx).await;
        true
    }
}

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
                Err(_) => Err(DiscoveryError::OperationFailed {
                    source_id: cid.clone(),
                    operation: "watch 重连".to_string(),
                    details: format!("操作超时({:?})", INSTANCE_FETCH_TIMEOUT),
                }),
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
    pub subscriptions: Arc<Mutex<SubscriptionMap>>,
    pub shutdown: CancellationToken,
    pub service_name: String,
    pub entry: Arc<ServiceWatchEntry>,
    pub cmd_rx: mpsc::Receiver<WatchSourceCmd>,
    pub metrics: Arc<DiscoveryMetrics>,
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

    tokio::spawn(async move {
        let mut active_generations: HashMap<String, u64> = HashMap::new();
        let mut next_gen: u64 = 0;
        let mut futs: FuturesUnordered<BoxedSourceFuture> = FuturesUnordered::new();
        let mut cleanup_armed = false;

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => {
                    for cid in active_generations.keys() {
                        metrics.watch_connected.with_label_values(&[cid, &svc]).set(0);
                    }
                    break;
                }
                _ = entry.tx.closed(), if cleanup_armed => {
                    let removed = {
                        let mut guard = subscriptions.lock();
                        if entry.tx.receiver_count() != 0 {
                            None
                        } else if guard
                            .get(&svc)
                            .and_then(|cell| cell.get())
                            .is_some_and(|current| Arc::ptr_eq(current, &entry))
                        {
                            guard.remove(&svc).and_then(|cell| cell.get().cloned())
                        } else {
                            None
                        }
                    };
                    if let Some(removed) = removed {
                        removed.cancelled.store(true, Ordering::Release);
                        for cid in active_generations.keys() {
                            metrics.watch_connected.with_label_values(&[cid, &svc]).set(0);
                        }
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
                            active_generations.insert(cid.clone(), next_gen);
                            metrics.watch_connected.with_label_values(&[&cid, &svc]).set(1);
                            futs.push(next_changed_future(cid, next_gen, client, rx));
                        }
                        Some(WatchSourceCmd::Remove { cid }) => {
                            if active_generations.remove(&cid).is_some() {
                                metrics.watch_connected.with_label_values(&[&cid, &svc]).set(0);
                            }
                        }
                        Some(WatchSourceCmd::ArmCleanup) => {
                            cleanup_armed = true;
                        }
                        None => break,
                    }
                }
                Some(ev) = futs.next(), if !futs.is_empty() => {
                    match ev {
                        SourceTaskOutput::Changed { cid, generation, client, rx, changed } => {
                            if active_generations.get(&cid).copied() != Some(generation) {
                                continue;
                            }
                            if entry.cancelled.load(Ordering::Acquire) || !is_client_current(&clients_ref, &client) {
                                active_generations.remove(&cid);
                                metrics.watch_connected.with_label_values(&[&cid, &svc]).set(0);
                                continue;
                            }
                            if changed.is_ok() {
                                let snap = rx.borrow().clone();
                                entry.insert_snapshot(cid.clone(), snap);
                                entry.publish();
                                futs.push(next_changed_future(cid, generation, client, rx));
                            } else {
                                metrics.watch_connected.with_label_values(&[&cid, &svc]).set(0);
                                log::warn!(
                                    "服务发现客户端 [id={}] 的服务 [{}] watch 已断开，开始自动重连",
                                    cid, svc
                                );
                                metrics.watch_reconnects.inc();
                                futs.push(next_reconnect_future(cid, generation, client, svc.clone(), Duration::from_secs(1)));
                            }
                        }
                        SourceTaskOutput::Reconnected { cid, generation, client, delay, outcome } => {
                            if active_generations.get(&cid).copied() != Some(generation) {
                                continue;
                            }
                            if entry.cancelled.load(Ordering::Acquire) || !is_client_current(&clients_ref, &client) {
                                active_generations.remove(&cid);
                                metrics.watch_connected.with_label_values(&[&cid, &svc]).set(0);
                                continue;
                            }
                            match outcome {
                                Ok(mut new_rx) => {
                                    let snap = new_rx.borrow_and_update().clone();
                                    entry.insert_snapshot(cid.clone(), snap);
                                    entry.publish();
                                    metrics.watch_connected.with_label_values(&[&cid, &svc]).set(1);
                                    log::info!("服务发现客户端 [id={}] 的服务 [{}] watch 已恢复", cid, svc);
                                    futs.push(next_changed_future(cid, generation, client, new_rx));
                                }
                                Err(e) => {
                                    metrics.watch_reconnect_failures.inc();
                                    log::warn!(
                                        "服务发现客户端 [id={}] 的服务 [{}] watch 重连失败，{} 秒后重试: {:?}",
                                        cid, svc, delay.as_secs(), e
                                    );
                                    let next_delay = (delay * 2).min(Duration::from_secs(30));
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
