pub mod retry;
pub mod subscription;

#[cfg(test)]
mod tests;

pub(crate) use retry::*;
pub(crate) use subscription::*;

use crate::ServiceInstance;
use crate::client::{DiscoveryClient, InstanceSnapshot};
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::future::join_all;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const DISPOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// 复合服务发现客户端，支持本地静态配置、Nacos、DNS、Eureka 等多源并存与按配置序优先级合并。
///
/// 通过 `watch` 通道聚合多源实例变更，消除回调函数重入、引用循环与 `retired` 双表状态机。
pub struct CompositeDiscoveryClient {
    clients: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    /// 已建立聚合 watch 的服务: service_name -> ServiceWatchEntry。
    subscriptions: Mutex<HashMap<String, Arc<ServiceWatchEntry>>>,
    /// 收编首拉重试后台任务，Drop 或 dispose 时统一取消并中止。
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
        for entry in self.subscriptions.lock().values() {
            entry.cancelled.store(true, Ordering::Release);
            entry.abort_all_forwarders();
        }
    }
}

impl CompositeDiscoveryClient {
    /// 构造复合服务发现客户端。
    pub fn new(clients: Vec<Arc<dyn DiscoveryClient>>) -> Self {
        Self {
            clients: Arc::new(ArcSwap::new(Arc::new(clients))),
            subscriptions: Mutex::new(HashMap::new()),
            retry_tasks: Mutex::new(JoinSet::new()),
            shutdown_token: CancellationToken::new(),
            service_change_notify: Arc::new(Notify::new()),
        }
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
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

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

        let subscriptions: Vec<Arc<ServiceWatchEntry>> =
            self.subscriptions.lock().values().cloned().collect();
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
    pub async fn get_services_by_source(&self) -> Vec<(String, Result<Vec<String>>)> {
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
    ) -> Vec<(Arc<dyn DiscoveryClient>, Result<T>)>
    where
        F: Fn(Arc<dyn DiscoveryClient>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        if clients.is_empty() {
            return Vec::new();
        }
        let futures = clients.iter().cloned().map(|client| {
            let fut = op(client.clone());
            async move {
                let outcome = match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, fut).await {
                    Ok(res) => res,
                    Err(_) => Err(anyhow::anyhow!("操作超时({:?})", INSTANCE_FETCH_TIMEOUT)),
                };
                (client, outcome)
            }
        });
        join_all(futures).await
    }

    /// 为单个适用子源拉取初始实例并建立 watch 转发任务。
    ///
    /// 返回 `(fetch_ok, subscribe_ok)` 供 `watch_service` 判定全部适用源是否均失败。
    async fn register_one_source(
        &self,
        client: &Arc<dyn DiscoveryClient>,
        service_name: &str,
        entry: &Arc<ServiceWatchEntry>,
    ) -> (bool, bool) {
        let fetch_res =
            tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(service_name)).await;
        let (initial, fetch_ok) = match fetch_res {
            Ok(Ok(insts)) => (insts, true),
            _ => {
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
                (Vec::new(), false)
            }
        };

        // 异步拉取返回后复查子源是否仍有效，防止与 remove_client/replace 竞态导致已删源实例回写残留
        if !is_client_current(&self.clients, client) || entry.cancelled.load(Ordering::Acquire) {
            return (fetch_ok, false);
        }

        let cid = client.client_id().to_string();
        let snapshot: InstanceSnapshot =
            initial.into_iter().map(Arc::new).collect::<Vec<_>>().into();
        entry.cache.lock().insert(cid.clone(), snapshot);

        let mut rx = match client.watch_service(service_name).await {
            Ok(rx) => rx,
            Err(e) => {
                log::warn!(
                    "子服务发现客户端 {} [id={}] 监听服务 [{}] 失败: {:?}",
                    client.client_name(),
                    cid,
                    service_name,
                    e
                );
                return (fetch_ok, false);
            }
        };

        if !is_client_current(&self.clients, client) || entry.cancelled.load(Ordering::Acquire) {
            return (fetch_ok, false);
        }

        let handle =
            self.spawn_watch_forwarder(client.clone(), service_name, entry.clone(), &mut rx);
        entry.forwarders.lock().push((cid, handle));
        (fetch_ok, true)
    }

    fn spawn_watch_forwarder(
        &self,
        client: Arc<dyn DiscoveryClient>,
        service_name: &str,
        entry: Arc<ServiceWatchEntry>,
        rx: &mut watch::Receiver<InstanceSnapshot>,
    ) -> tokio::task::JoinHandle<()> {
        let mut rx = rx.clone();
        // 标记当前值已读，仅转发后续新增推送（初始快照已在 register_one_source 写入）
        rx.borrow_and_update();
        let clients_ref = self.clients.clone();
        let shutdown = self.shutdown_token.clone();
        let cid = client.client_id().to_string();
        let svc = service_name.to_string();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    changed = rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
                if entry.cancelled.load(Ordering::Acquire)
                    || !is_client_current(&clients_ref, &client)
                {
                    log::debug!(
                        "服务发现客户端 [id={}] 的晚到推送已被丢弃(源已移除或替换)",
                        cid
                    );
                    break;
                }
                let snap = rx.borrow().clone();
                entry.cache.lock().insert(cid.clone(), snap);
                entry.publish();
            }
            log::debug!("子源 [id={}] 服务 [{}] watch 转发任务已退出", cid, svc);
        })
    }
}

#[async_trait]
impl DiscoveryClient for CompositeDiscoveryClient {
    fn client_name(&self) -> &str {
        "Composite"
    }

    fn client_id(&self) -> &str {
        "composite"
    }

    async fn dispose(&self) -> Result<()> {
        self.shutdown_token.cancel();
        self.retry_tasks.lock().abort_all();

        let entries: Vec<Arc<ServiceWatchEntry>> = {
            let mut map = self.subscriptions.lock();
            map.drain().map(|(_, v)| v).collect()
        };
        for entry in entries {
            entry.cancelled.store(true, Ordering::Release);
            entry.abort_all_forwarders();
        }

        let clients = self.clients.load_full();
        let results =
            Self::fanout_with_timeout(&clients, |c| async move { c.dispose().await }).await;
        for (client, res) in results {
            if let Err(e) = res {
                log::warn!(
                    "子服务发现客户端 {} [id={}] 停机销毁失败: {:?}",
                    client.client_name(),
                    client.client_id(),
                    e
                );
            }
        }
        Ok(())
    }

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        let clients = self.clients.load_full();
        if clients.is_empty() {
            return Ok(Vec::new());
        }
        let svc = service_name.to_string();
        let results = Self::fanout_with_timeout(&clients, |c| {
            let svc = svc.clone();
            async move { c.get_instances(&svc).await }
        })
        .await;

        let mut all_instances = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut errors = Vec::new();
        let mut success_count = 0usize;

        for (client, outcome) in results {
            match outcome {
                Ok(instances) => {
                    success_count += 1;
                    for inst in instances {
                        if seen_ids.insert(inst.instance_id.clone()) {
                            all_instances.push(inst);
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 [id={}] 获取服务 [service={}] 实例失败: {:?}",
                        client.client_id(),
                        service_name,
                        e
                    );
                    errors.push(format!("{}: {:?}", client.client_name(), e));
                }
            }
        }

        if success_count == 0 {
            return Err(anyhow::anyhow!(
                "复合服务发现客户端获取服务实例全部失败: {}",
                errors.join("; ")
            ));
        }
        Ok(all_instances)
    }

    async fn get_services(&self) -> Result<Vec<String>> {
        let clients = self.clients.load_full();
        let results =
            Self::fanout_with_timeout(&clients, |c| async move { c.get_services().await }).await;

        let mut all_services = HashSet::new();
        let mut errors = Vec::new();
        for (client, outcome) in results {
            match outcome {
                Ok(services) => all_services.extend(services),
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 [id={}] 获取服务列表失败: {:?}",
                        client.client_id(),
                        e
                    );
                    errors.push(format!("{}: {:?}", client.client_id(), e));
                }
            }
        }
        if !errors.is_empty() {
            return Err(anyhow::anyhow!(
                "复合服务发现客户端获取服务列表部分失败,不返回不完整集合: {}",
                errors.join("; ")
            ));
        }
        Ok(all_services.into_iter().collect())
    }

    async fn get_services_with_source(&self) -> Result<Vec<(String, String)>> {
        let clients = self.clients.load_full();
        let results =
            Self::fanout_with_timeout(&clients, |c| async move { c.get_services().await }).await;

        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for (client, outcome) in results {
            if let Ok(services) = outcome {
                let name = client.client_name().to_string();
                for svc in services {
                    if seen.insert(svc.clone()) {
                        result.push((svc, name.clone()));
                    }
                }
            }
        }
        Ok(result)
    }

    async fn watch_service(&self, service_name: &str) -> Result<watch::Receiver<InstanceSnapshot>> {
        if let Some(existing) = self.subscriptions.lock().get(service_name).cloned() {
            return Ok(existing.tx.subscribe());
        }

        let clients = self.clients.load_full();
        let applicable: Vec<Arc<dyn DiscoveryClient>> = clients
            .iter()
            .filter(|c| c.supports_service(service_name))
            .cloned()
            .collect();
        let entry = Arc::new(ServiceWatchEntry::new(
            applicable
                .iter()
                .map(|c| c.client_id().to_string())
                .collect(),
        ));
        {
            let mut map = self.subscriptions.lock();
            if let Some(existing) = map.get(service_name) {
                return Ok(existing.tx.subscribe());
            }
            map.insert(service_name.to_string(), entry.clone());
        }

        let reg_futures = applicable.iter().map(|client| {
            let entry_ref = &entry;
            async move {
                let outcome = self
                    .register_one_source(client, service_name, entry_ref)
                    .await;
                (client.client_name().to_string(), outcome)
            }
        });
        let outcomes = join_all(reg_futures).await;

        let mut failed_fetch = 0usize;
        let mut failed_watch = 0usize;
        for (_, (fetch_ok, watch_ok)) in &outcomes {
            if !fetch_ok {
                failed_fetch += 1;
            }
            if !watch_ok {
                failed_watch += 1;
            }
        }

        if !applicable.is_empty()
            && failed_fetch == applicable.len()
            && failed_watch == applicable.len()
        {
            entry.cancelled.store(true, Ordering::Release);
            entry.abort_all_forwarders();
            let mut map = self.subscriptions.lock();
            if map
                .get(service_name)
                .map(|s| Arc::ptr_eq(s, &entry))
                .unwrap_or(false)
            {
                map.remove(service_name);
            }
            return Err(anyhow::anyhow!(
                "复合服务发现客户端监听服务 [{}] 失败: 全部 {} 个适用子源初始拉取与订阅均失败",
                service_name,
                applicable.len()
            ));
        }

        entry.publish();
        Ok(entry.tx.subscribe())
    }
}
