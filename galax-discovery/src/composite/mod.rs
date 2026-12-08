pub mod retry;
pub mod subscription;

#[cfg(test)]
mod tests;

pub(crate) use retry::*;
pub(crate) use subscription::*;

use crate::ServiceInstance;
use crate::client::{DiscoveryCallback, DiscoveryClient, InstanceSnapshot, SubscriptionToken};
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// 复合服务发现客户端,支持本地配置与动态注册中心的多源共存。
pub struct CompositeDiscoveryClient {
    clients: Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
    /// 已建立订阅的服务:service_name -> 订阅上下文(子源 cache + 合并回调)。
    subscriptions: Mutex<HashMap<String, Arc<ServiceSubscription>>>,
    /// 已被新订阅替换、但尚未被 unsubscribe 的旧订阅:service_name -> 旧订阅列表。
    retired: Mutex<HashMap<String, Vec<Arc<ServiceSubscription>>>>,
    /// 收编首拉重试后台任务，Drop 时统一取消并中止
    retry_tasks: Mutex<JoinSet<()>>,
    /// 复合客户端优雅停机取消令牌
    shutdown_token: CancellationToken,
    /// 发现源或实例集合变化通知器，用于即时唤醒动态路由发现循环
    service_change_notify: Arc<Notify>,
}

impl Drop for CompositeDiscoveryClient {
    fn drop(&mut self) {
        self.shutdown_token.cancel();
        self.retry_tasks.lock().abort_all();
    }
}

impl CompositeDiscoveryClient {
    pub fn new(clients: Vec<Arc<dyn DiscoveryClient>>) -> Self {
        Self {
            clients: Arc::new(ArcSwap::new(Arc::new(clients))),
            subscriptions: Mutex::new(HashMap::new()),
            retired: Mutex::new(HashMap::new()),
            retry_tasks: Mutex::new(JoinSet::new()),
            shutdown_token: CancellationToken::new(),
            service_change_notify: Arc::new(Notify::new()),
        }
    }

    /// 返回服务集合变更唤醒句柄，供控制面动态路由循环监听以消除盲目轮询延迟。
    pub fn service_change_notifier(&self) -> Arc<Notify> {
        self.service_change_notify.clone()
    }

    /// 运行期新增子客户端;若 id 已存在则视为更新(先移除旧的再压入新的)。
    pub async fn add_client(&self, client: Arc<dyn DiscoveryClient>) {
        let replaced = {
            let current = self.clients.load_full();
            current
                .iter()
                .find(|c| c.client_id() == client.client_id())
                .cloned()
        };
        self.clients.rcu(|existing| {
            let mut next: Vec<Arc<dyn DiscoveryClient>> = (**existing).clone();
            if let Some(pos) = next
                .iter()
                .position(|c| c.client_id() == client.client_id())
            {
                next[pos] = client.clone();
            } else {
                next.push(client.clone());
            }
            Arc::new(next)
        });

        if let Some(old) = replaced {
            if let Err(e) = old.dispose().await {
                log::warn!(
                    "服务发现客户端 [id={}] 销毁失败: {:?}",
                    client.client_id(),
                    e
                );
            }
        }

        let subscriptions: Vec<(String, Arc<ServiceSubscription>)> = self
            .subscriptions
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (svc, sub) in subscriptions {
            let cid = client.client_id().to_string();
            {
                let mut order = sub.order.lock();
                // 同 ID 替换保持原有位置，若不存在才追加到末尾（保持配置序首源胜出优先级）
                if !order.iter().any(|x| x == &cid) {
                    order.push(cid);
                }
            }
            self.register_one_source(&client, &svc, &sub).await;
            (sub.callback)(sub.merge_cache());
        }
        self.service_change_notify.notify_one();
    }

    /// 运行期按 id 移除子客户端,并对其执行 [`DiscoveryClient::dispose`]。
    pub async fn remove_client(&self, id: &str) -> bool {
        let target = {
            let current = self.clients.load_full();
            current.iter().find(|c| c.client_id() == id).cloned()
        };
        let target = match target {
            Some(c) => c,
            None => return false,
        };

        self.clients.rcu(|existing| {
            let next: Vec<Arc<dyn DiscoveryClient>> = (*existing)
                .iter()
                .filter(|c| c.client_id() != id)
                .cloned()
                .collect();
            Arc::new(next)
        });

        let subscriptions: Vec<Arc<ServiceSubscription>> =
            self.subscriptions.lock().values().cloned().collect();
        for sub in subscriptions {
            sub.order.lock().retain(|x| x != id);
            sub.child_tokens.lock().retain(|(cid, _)| cid != id);
            if sub.cache.lock().remove(id).is_some() {
                (sub.callback)(sub.merge_cache());
            }
        }

        if let Err(e) = target.dispose().await {
            log::warn!("服务发现客户端 [id={}] 销毁失败: {:?}", id, e);
        }

        self.service_change_notify.notify_one();
        true
    }

    /// 按子客户端粒度并发拉取服务名列表（容错隔离）。
    ///
    /// 返回每个子源 `(client_id, Result<Vec<String>>)`，供动态路由等调用方按源粒度做增量合并与故障保留，
    /// 避免单一发现源抖动拖垮全部健康源的服务发现。
    pub async fn get_services_by_source(&self) -> Vec<(String, Result<Vec<String>>)> {
        let clients = self.clients.load_full();
        if clients.is_empty() {
            return Vec::new();
        }
        let futures: Vec<_> = clients
            .iter()
            .cloned()
            .map(|client| async move {
                let id = client.client_id().to_string();
                let outcome =
                    match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_services()).await
                    {
                        Ok(res) => res,
                        Err(_) => Err(anyhow::anyhow!(
                            "拉取服务列表超时({:?})",
                            INSTANCE_FETCH_TIMEOUT
                        )),
                    };
                (id, outcome)
            })
            .collect();
        futures::future::join_all(futures).await
    }

    /// 返回当前所有子客户端的 id 列表。
    pub fn client_ids(&self) -> Vec<String> {
        self.clients
            .load_full()
            .iter()
            .map(|c| c.client_id().to_string())
            .collect()
    }

    /// 为单个子源建立订阅
    async fn register_one_source(
        &self,
        client: &Arc<dyn DiscoveryClient>,
        service_name: &str,
        sub: &Arc<ServiceSubscription>,
    ) {
        use tokio::time::timeout;

        let initial =
            match timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(service_name)).await {
                Ok(Ok(insts)) => insts,
                _ => {
                    spawn_initial_fetch_retry(
                        &self.retry_tasks,
                        InitialFetchRetryParams {
                            client: client.clone(),
                            clients_ref: self.clients.clone(),
                            service_name: service_name.to_string(),
                            sub: sub.clone(),
                            cancelled: sub.cancelled.clone(),
                            shutdown_token: self.shutdown_token.clone(),
                        },
                    );
                    vec![]
                }
            };
        let snapshot: InstanceSnapshot =
            initial.into_iter().map(Arc::new).collect::<Vec<_>>().into();
        let client_id = client.client_id().to_string();
        sub.cache.lock().insert(client_id, snapshot);

        match Self::register_callback(client, &self.clients, service_name, sub).await {
            Ok(token) => {
                sub.child_tokens
                    .lock()
                    .push((client.client_id().to_string(), token));
            }
            Err(e) => log::warn!("{}", e),
        }
    }

    /// 为单个子源注册变更回调
    async fn register_callback(
        client: &Arc<dyn DiscoveryClient>,
        clients_ref: &Arc<ArcSwap<Vec<Arc<dyn DiscoveryClient>>>>,
        service_name: &str,
        sub: &Arc<ServiceSubscription>,
    ) -> Result<SubscriptionToken> {
        let sub_clone = sub.clone();
        let cid = client.client_id().to_string();
        let cid_for_callback = cid.clone();
        let client_for_callback = client.clone();
        let clients_ref_owned = clients_ref.clone();
        let cid_for_identity = cid_for_callback.clone();
        let sub_callback = Arc::new(move |new_insts: InstanceSnapshot| {
            let still_current = clients_ref_owned
                .load_full()
                .iter()
                .any(|c| c.client_id() == cid_for_identity && Arc::ptr_eq(c, &client_for_callback));
            if !still_current {
                log::debug!(
                    "服务发现客户端 [id={}] 的晚到推送已被丢弃(源已被移除或替换)",
                    cid_for_identity
                );
                return;
            }
            sub_clone
                .cache
                .lock()
                .insert(cid_for_callback.clone(), new_insts);
            (sub_clone.callback)(sub_clone.merge_cache());
        });

        let token = client
            .subscribe(service_name, sub_callback)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "子服务发现客户端 {} 订阅服务 [{}] 失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                )
            })?;

        let still_current = clients_ref
            .load_full()
            .iter()
            .any(|c| c.client_id() == cid && Arc::ptr_eq(c, client));
        if !still_current {
            if let Err(e) = client.unsubscribe(service_name, &token).await {
                log::warn!(
                    "子服务发现客户端 {} 订阅服务 [{}] 在注册期间已被移除,注销晚到的订阅失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                );
            }
            return Err(anyhow::anyhow!(
                "子服务发现客户端 {} 订阅服务 [{}] 在注册期间已被移除,已注销晚到的订阅",
                client.client_name(),
                service_name
            ));
        }
        Ok(token)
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

    async fn get_instances(&self, service_name: &str) -> Result<Vec<ServiceInstance>> {
        let clients = self.clients.load_full();
        if clients.is_empty() {
            return Ok(Vec::new());
        }

        let futures: Vec<_> = clients
            .iter()
            .cloned()
            .map(|client| {
                let svc = service_name.to_string();
                async move {
                    let id = client.client_id().to_string();
                    let name = client.client_name().to_string();
                    let res =
                        tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&svc))
                            .await;
                    let outcome = match res {
                        Ok(Ok(instances)) => Ok(instances),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(anyhow::anyhow!("拉取超时({:?})", INSTANCE_FETCH_TIMEOUT)),
                    };
                    (id, name, outcome)
                }
            })
            .collect();
        let results = futures::future::join_all(futures).await;

        let mut all_instances = Vec::new();
        let mut seen_ids = HashSet::new();
        let mut errors = Vec::new();
        let mut success_count = 0;

        for (id, name, outcome) in results {
            match outcome {
                Ok(instances) => {
                    success_count += 1;
                    for inst in instances {
                        if !seen_ids.contains(inst.instance_id.as_str()) {
                            seen_ids.insert(inst.instance_id.clone());
                            all_instances.push(inst);
                        }
                    }
                }
                Err(e) => {
                    log::warn!(
                        "服务发现客户端 [id={}] 获取服务 [service={}] 实例失败: {:?}",
                        id,
                        service_name,
                        e
                    );
                    errors.push(format!("{}: {:?}", name, e));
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
        if clients.is_empty() {
            return Ok(Vec::new());
        }
        let futures: Vec<_> = clients
            .iter()
            .cloned()
            .map(|client| async move {
                let id = client.client_id().to_string();
                let outcome =
                    match tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_services()).await
                    {
                        Ok(res) => res,
                        Err(_) => Err(anyhow::anyhow!(
                            "拉取服务列表超时({:?})",
                            INSTANCE_FETCH_TIMEOUT
                        )),
                    };
                (id, outcome)
            })
            .collect();
        let results = futures::future::join_all(futures).await;

        let mut all_services = HashSet::new();
        let mut errors: Vec<String> = Vec::new();
        for (id, outcome) in results {
            match outcome {
                Ok(services) => {
                    all_services.extend(services);
                }
                Err(e) => {
                    log::warn!("服务发现客户端 [id={}] 获取服务列表失败: {:?}", id, e);
                    errors.push(format!("{}: {:?}", id, e));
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
        if clients.is_empty() {
            return Ok(Vec::new());
        }
        let futures: Vec<_> = clients
            .iter()
            .cloned()
            .map(|client| async move {
                let name = client.client_name().to_string();
                let outcome =
                    tokio::time::timeout(INSTANCE_FETCH_TIMEOUT, client.get_services()).await;
                (name, outcome)
            })
            .collect();
        let results = futures::future::join_all(futures).await;

        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for (client_name, outcome) in results {
            if let Ok(Ok(services)) = outcome {
                for svc in services {
                    if seen.insert(svc.clone()) {
                        result.push((svc, client_name.clone()));
                    }
                }
            }
        }
        Ok(result)
    }

    async fn subscribe(
        &self,
        service_name: &str,
        callback: DiscoveryCallback,
    ) -> Result<SubscriptionToken> {
        let clients = self.clients.load_full();
        let cancelled = Arc::new(AtomicBool::new(false));
        let subscription = Arc::new(ServiceSubscription {
            token: SubscriptionToken::new(),
            cache: Mutex::new(BTreeMap::new()),
            order: Mutex::new(clients.iter().map(|c| c.client_id().to_string()).collect()),
            child_tokens: Mutex::new(Vec::new()),
            callback,
            cancelled: cancelled.clone(),
        });

        {
            let mut map = self.subscriptions.lock();
            if let Some(old) = map.insert(service_name.to_string(), subscription.clone()) {
                old.cancelled.store(true, Ordering::SeqCst);
                self.retired
                    .lock()
                    .entry(service_name.to_string())
                    .or_default()
                    .push(old);
            }
        }

        let mut failed_fetch: Vec<String> = Vec::new();
        {
            use futures::future::join_all;
            use tokio::time::timeout;
            let futures: Vec<_> = clients
                .iter()
                .cloned()
                .map(|client| {
                    let svc = service_name.to_string();
                    async move {
                        let id = client.client_id().to_string();
                        let name = client.client_name().to_string();
                        let res = timeout(INSTANCE_FETCH_TIMEOUT, client.get_instances(&svc)).await;
                        let (insts, ok) = match res {
                            Ok(Ok(i)) => (i, true),
                            _ => (vec![], false),
                        };
                        (id, name, insts, ok)
                    }
                })
                .collect();
            for (id, name, insts, ok) in join_all(futures).await {
                if !ok {
                    failed_fetch.push(name);
                    if let Some(client) = clients.iter().find(|c| c.client_id() == id) {
                        spawn_initial_fetch_retry(
                            &self.retry_tasks,
                            InitialFetchRetryParams {
                                client: client.clone(),
                                clients_ref: self.clients.clone(),
                                service_name: service_name.to_string(),
                                sub: subscription.clone(),
                                cancelled: cancelled.clone(),
                                shutdown_token: self.shutdown_token.clone(),
                            },
                        );
                    }
                }
                let snapshot: InstanceSnapshot =
                    insts.into_iter().map(Arc::new).collect::<Vec<_>>().into();
                subscription.cache.lock().insert(id, snapshot);
            }
        }

        let supported_clients: Vec<_> = clients
            .iter()
            .filter(|c| c.supports_service(service_name))
            .cloned()
            .collect();
        let reg_futures: Vec<_> = supported_clients
            .iter()
            .map(|client| {
                let clients_ref = &self.clients;
                let sub_ref = &subscription;
                async move {
                    let res =
                        Self::register_callback(client, clients_ref, service_name, sub_ref).await;
                    (client.clone(), res)
                }
            })
            .collect();
        let reg_results = futures::future::join_all(reg_futures).await;
        let mut failed_subscribe: Vec<String> = Vec::new();
        for (client, res) in reg_results {
            match res {
                Ok(token) => subscription
                    .child_tokens
                    .lock()
                    .push((client.client_id().to_string(), token)),
                Err(e) => {
                    log::warn!(
                        "子服务发现客户端 {} 订阅服务 [{}] 失败: {:?}",
                        client.client_name(),
                        service_name,
                        e
                    );
                    failed_subscribe.push(client.client_name().to_string());
                }
            }
        }

        if !clients.is_empty()
            && failed_fetch.len() == clients.len()
            && failed_subscribe.len() == clients.len()
        {
            let mut map = self.subscriptions.lock();
            let is_current = map
                .get(service_name)
                .map(|s| Arc::ptr_eq(s, &subscription))
                .unwrap_or(false);
            if is_current {
                map.remove(service_name);
                if let Some(old) = self
                    .retired
                    .lock()
                    .get_mut(service_name)
                    .and_then(|v| v.pop())
                {
                    old.cancelled.store(false, Ordering::Release);
                    map.insert(service_name.to_string(), old);
                }
            }
            drop(map);
            cancelled.store(true, Ordering::Relaxed);
            return Err(anyhow::anyhow!(
                "复合服务发现客户端订阅服务 [{}] 失败:全部 {} 个子源初始拉取与订阅注册均失败(拉取失败源: {},订阅失败源: {})",
                service_name,
                clients.len(),
                failed_fetch.join(", "),
                failed_subscribe.join(", ")
            ));
        }

        (subscription.callback)(subscription.merge_cache());

        Ok(subscription.token)
    }

    async fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) -> Result<()> {
        let removed = {
            let mut map = self.subscriptions.lock();
            let from_current = map.get(service_name).filter(|s| s.token == *token).cloned();
            match from_current {
                Some(s) => {
                    map.remove(service_name);
                    Some(s)
                }
                None => {
                    let mut retired = self.retired.lock();
                    let mut removed = None;
                    if let Some(list) = retired.get_mut(service_name) {
                        if let Some(idx) = list.iter().position(|s| s.token == *token) {
                            removed = Some(list.remove(idx));
                        }
                    }
                    if removed.is_some()
                        && retired
                            .get(service_name)
                            .map(|list| list.is_empty())
                            .unwrap_or(false)
                    {
                        retired.remove(service_name);
                    }
                    removed
                }
            }
        };
        let Some(subscription) = removed else {
            return Ok(());
        };
        subscription.cancelled.store(true, Ordering::SeqCst);

        let child_tokens: Vec<(String, SubscriptionToken)> =
            subscription.child_tokens.lock().clone();
        let clients = self.clients.load_full();
        for (cid, token) in child_tokens {
            let Some(client) = clients.iter().find(|c| c.client_id() == cid) else {
                continue;
            };
            if let Err(e) = client.unsubscribe(service_name, &token).await {
                log::warn!(
                    "子服务发现客户端 {} 取消订阅服务 [{}] 失败: {:?}",
                    client.client_name(),
                    service_name,
                    e
                );
            }
        }
        Ok(())
    }
}
