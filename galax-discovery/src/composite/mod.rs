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
use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Notify, watch};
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
                entry.abort_all_forwarders();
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
                entry.abort_client_forwarders(&cid);
                entry.cache.lock().remove(&cid);
            }
            if let Err(e) = tokio::time::timeout(DISPOSE_TIMEOUT, old.dispose()).await {
                log::warn!("服务发现客户端 [id={}] 替换前销毁超时: {:?}", cid, e);
            }
        }

        for (svc, entry) in subscriptions {
            if !client.supports_service(&svc) {
                continue;
            }
            {
                let mut order = entry.order.lock();
                if !order.iter().any(|x| x == &cid) {
                    order.push(cid.clone());
                }
            }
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
            entry.abort_client_forwarders(id);
            entry.order.lock().retain(|x| x != id);
            if entry.cache.lock().remove(id).is_some() {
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

    /// 启动一次接收端关闭监控；所有 `watch::Receiver` 释放后自动清理聚合订阅。
    fn ensure_cleanup_monitor(&self, service_name: &str, entry: Arc<ServiceWatchEntry>) {
        if !entry.try_start_cleanup_monitor() {
            return;
        }
        let subscriptions = self.subscriptions.clone();
        let clients = self.clients.clone();
        let shutdown = self.shutdown_token.clone();
        let svc = service_name.to_string();
        let mut tasks = self.retry_tasks.lock();
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            let removed = loop {
                tokio::select! {
                    _ = entry.tx.closed() => {}
                    _ = shutdown.cancelled() => return,
                }

                let mut map = subscriptions.lock();
                let current_opt = map
                    .get(&svc)
                    .and_then(|cell| cell.get())
                    .filter(|current| Arc::ptr_eq(current, &entry));
                let Some(current) = current_opt else {
                    return;
                };
                // 唤醒加锁窗口内若有并发 watch_service 重新订阅，receiver_count > 0，继续监听下一轮关闭
                if current.tx.receiver_count() > 0 {
                    continue;
                }
                break map.remove(&svc).and_then(|cell| cell.get().cloned());
            };
            let Some(removed) = removed else {
                return;
            };
            removed.cancelled.store(true, Ordering::Release);
            removed.abort_all_forwarders();

            let applicable: Vec<Arc<dyn DiscoveryClient>> = clients
                .load()
                .iter()
                .filter(|client| client.supports_service(&svc))
                .cloned()
                .collect();
            let _ = Self::fanout_with_timeout(&applicable, |client| {
                let svc = svc.clone();
                async move { client.unwatch_service(&svc).await }
            })
            .await;
            log::debug!("聚合服务 [{}] 的最后接收端已释放，订阅资源已回收", svc);
        });
    }

    /// 为单个适用子源建立单次 `watch_service` 订阅（复用其预置初始快照，消除多余 `get_instances` 调用）并启动转发任务。
    ///
    /// 返回 `(fetch_ok, subscribe_ok)` 供 `watch_service` 判定全部适用源是否均失败。
    async fn register_one_source(
        &self,
        client: &Arc<dyn DiscoveryClient>,
        service_name: &str,
        entry: &Arc<ServiceWatchEntry>,
    ) -> (bool, bool) {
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
                        metrics: self.metrics.clone(),
                        client: client.clone(),
                        clients_ref: self.clients.clone(),
                        service_name: service_name.to_string(),
                        entry: entry.clone(),
                        cancelled: entry.cancelled.clone(),
                        shutdown_token: self.shutdown_token.clone(),
                    },
                );
                return (false, false);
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
                        metrics: self.metrics.clone(),
                        client: client.clone(),
                        clients_ref: self.clients.clone(),
                        service_name: service_name.to_string(),
                        entry: entry.clone(),
                        cancelled: entry.cancelled.clone(),
                        shutdown_token: self.shutdown_token.clone(),
                    },
                );
                return (false, false);
            }
        };

        // 异步订阅返回后复查子源是否仍有效，防止与 remove_client/replace 竞态导致已删源实例回写残留
        if !is_client_current(&self.clients, client) || entry.cancelled.load(Ordering::Acquire) {
            return (true, false);
        }

        let snapshot = rx.borrow_and_update().clone();
        entry.cache.lock().insert(cid.clone(), snapshot);

        let handle = spawn_watch_forwarder_task(
            client.clone(),
            self.clients.clone(),
            self.shutdown_token.clone(),
            service_name,
            entry.clone(),
            rx,
            self.metrics.clone(),
        );
        entry.forwarders.lock().push((cid, handle));
        (true, true)
    }
}

pub(crate) fn spawn_watch_forwarder_task(
    client: Arc<dyn DiscoveryClient>,
    clients_ref: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    shutdown: CancellationToken,
    service_name: &str,
    entry: Arc<ServiceWatchEntry>,
    mut rx: watch::Receiver<InstanceSnapshot>,
    metrics: Arc<DiscoveryMetrics>,
) -> tokio::task::JoinHandle<()> {
    let cid = client.client_id().to_string();
    let svc = service_name.to_string();

    tokio::spawn(async move {
        metrics
            .watch_connected
            .with_label_values(&[&cid, &svc])
            .set(1);

        'watch: loop {
            let changed = tokio::select! {
                _ = shutdown.cancelled() => {
                    metrics.watch_connected.with_label_values(&[&cid, &svc]).set(0);
                    break;
                }
                changed = rx.changed() => changed,
            };

            if changed.is_err() {
                metrics
                    .watch_connected
                    .with_label_values(&[&cid, &svc])
                    .set(0);
                if entry.cancelled.load(Ordering::Acquire)
                    || !is_client_current(&clients_ref, &client)
                {
                    break;
                }
                log::warn!(
                    "服务发现客户端 [id={}] 的服务 [{}] watch 已断开，开始自动重连",
                    cid,
                    svc
                );
            } else {
                if entry.cancelled.load(Ordering::Acquire)
                    || !is_client_current(&clients_ref, &client)
                {
                    metrics
                        .watch_connected
                        .with_label_values(&[&cid, &svc])
                        .set(0);
                    log::debug!(
                        "服务发现客户端 [id={}] 的晚到推送已被丢弃(源已移除或替换)",
                        cid
                    );
                    break;
                }
                let snap = rx.borrow().clone();
                entry.cache.lock().insert(cid.clone(), snap);
                entry.publish();
                continue;
            }

            let mut retry_delay = Duration::from_secs(1);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => {
                        metrics.watch_connected.with_label_values(&[&cid, &svc]).set(0);
                        break 'watch;
                    }
                    _ = tokio::time::sleep(retry_delay) => {}
                }

                metrics.watch_reconnects.inc();
                match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.watch_service(&svc)).await
                {
                    Ok(Ok(mut new_rx)) => {
                        if entry.cancelled.load(Ordering::Acquire)
                            || !is_client_current(&clients_ref, &client)
                        {
                            metrics
                                .watch_connected
                                .with_label_values(&[&cid, &svc])
                                .set(0);
                            break 'watch;
                        }
                        let snap = new_rx.borrow_and_update().clone();
                        entry.cache.lock().insert(cid.clone(), snap);
                        entry.publish();
                        metrics
                            .watch_connected
                            .with_label_values(&[&cid, &svc])
                            .set(1);
                        rx = new_rx;
                        log::info!("服务发现客户端 [id={}] 的服务 [{}] watch 已恢复", cid, svc);
                        continue 'watch;
                    }
                    Ok(Err(e)) => {
                        metrics.watch_reconnect_failures.inc();
                        log::warn!(
                            "服务发现客户端 [id={}] 的服务 [{}] watch 重连失败，{} 秒后重试: {:?}",
                            cid,
                            svc,
                            retry_delay.as_secs(),
                            e
                        );
                    }
                    Err(_) => {
                        metrics.watch_reconnect_failures.inc();
                        log::warn!(
                            "服务发现客户端 [id={}] 的服务 [{}] watch 重连超时({:?})，{} 秒后重试",
                            cid,
                            svc,
                            INSTANCE_FETCH_TIMEOUT,
                            retry_delay.as_secs()
                        );
                    }
                }
                retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
            }
        }
        log::debug!("子源 [id={}] 服务 [{}] watch 转发任务已退出", cid, svc);
    })
}
