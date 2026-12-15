mod aggregator;
mod client;
mod retry;
mod subscription;

#[cfg(test)]
mod tests;

pub(crate) use aggregator::{AggregatorTaskParams, spawn_service_aggregator_task};
pub(crate) use retry::*;
pub(crate) use subscription::*;

use crate::client::DiscoveryClient;
use crate::core::registry::SubscriptionRegistry;
use crate::metrics::DiscoveryMetrics;
use crate::{DiscoveryError, DiscoveryResult};
use arc_swap::ArcSwap;
use futures::future::join_all;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const DISPOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// 复合服务发现客户端，支持本地静态配置、Nacos、DNS、Eureka 等多源并存与按配置序优先级合并。
///
/// 通过 `watch` 通道聚合多源实例变更，消除回调函数重入、引用循环与 `retired` 双表状态机。
pub struct CompositeDiscoveryClient {
    /// 当前复合发现客户端的独立指标。
    metrics: Arc<DiscoveryMetrics>,
    clients: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    /// 串行化 `clients` 与 `subscriptions` 的同步状态变更，不跨 `.await` 持有。
    client_write_lock: Mutex<()>,
    /// 已建立聚合 watch 的服务注册表：统一负责并发首建、失败回滚与零接收端清理。
    subscriptions: Arc<SubscriptionRegistry<ServiceWatchEntry>>,
    /// 首拉失败退避重试后台任务，Drop 或 dispose 时统一取消并中止。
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
        for entry in self.subscriptions.entries() {
            entry.cancelled.store(true, Ordering::Release);
            entry.abort_aggregator();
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
            subscriptions: Arc::new(SubscriptionRegistry::new()),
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
        if self.shutdown_token.is_cancelled() {
            log::warn!(
                "复合发现源已停机，拒绝新增子客户端 [id={}]",
                client.client_id()
            );
            return;
        }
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

            let subscriptions = self.subscriptions.entries_with_services();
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

        let applicable: Vec<(String, Arc<ServiceWatchEntry>)> = subscriptions
            .into_iter()
            .filter(|(svc, entry)| {
                !entry.cancelled.load(Ordering::Acquire) && client.supports_service(svc)
            })
            .collect();
        for (_, entry) in &applicable {
            entry.ensure_order(&cid);
        }
        join_all(applicable.into_iter().map(|(svc, entry)| {
            let client = &client;
            async move {
                let _ = self.register_one_source(client, &svc, &entry).await;
                entry.publish();
            }
        }))
        .await;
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

            let subscriptions = self.subscriptions.entries();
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
