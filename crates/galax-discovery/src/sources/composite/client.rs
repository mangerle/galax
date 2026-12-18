use super::{CompositeDiscoveryClient, ServiceWatchEntry};
use crate::ServiceInstance;
use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::{DiscoveryError, DiscoveryResult};
use async_trait::async_trait;
use futures::future::join_all;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::watch;

/// 初始化期间订阅条目的 RAII 清理守卫。
///
/// 初始化被调用方超时/取消导致 Future 在中途 drop 时不会执行后续显式清理分支，
/// 守卫自动取消条目、终止聚合任务并异步退订已建立的子源订阅，防止协程与订阅泄漏。
struct PendingEntryGuard {
    entry: Arc<ServiceWatchEntry>,
    applicable: Vec<Arc<dyn DiscoveryClient>>,
    service_name: String,
    committed: bool,
}

impl PendingEntryGuard {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PendingEntryGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.entry.cancelled.store(true, Ordering::Release);
        self.entry.abort_aggregator();
        let applicable = std::mem::take(&mut self.applicable);
        if applicable.is_empty() {
            return;
        }
        let service_name = self.service_name.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                for child in applicable {
                    if let Err(error) = child.unwatch_service(&service_name).await {
                        log::debug!(
                            "取消初始化后的子源退订失败 [service={}, child={}]: {:?}",
                            service_name,
                            child.client_id(),
                            error
                        );
                    }
                }
            });
        }
    }
}

impl CompositeDiscoveryClient {
    /// 拒绝已停机复合客户端的后续数据面操作。
    fn ensure_active(&self) -> DiscoveryResult<()> {
        if self.lifecycle.is_cancelled() {
            return Err(DiscoveryError::source_disposed(self.client_id()));
        }
        Ok(())
    }
}

#[async_trait]
impl DiscoveryQuery for CompositeDiscoveryClient {
    fn client_name(&self) -> &str {
        "Composite"
    }

    fn client_id(&self) -> &str {
        "composite"
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        self.ensure_active()?;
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
                    errors.push(format!("{}: {e:#}", client.client_name()));
                }
            }
        }

        if success_count == 0 {
            return Err(DiscoveryError::AllInstancesFailed {
                details: errors.join("; "),
            });
        }
        Ok(all_instances)
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        self.ensure_active()?;
        let clients = self.clients.load_full();
        let results =
            Self::fanout_with_timeout(&clients, |c| async move { c.get_services().await }).await;

        let mut all_services = HashSet::new();
        let mut errors = Vec::new();
        for (client, outcome) in results {
            match outcome {
                Ok(services) => all_services.extend(services),
                Err(e) => {
                    errors.push(format!("{}: {e:#}", client.client_id()));
                }
            }
        }
        if !errors.is_empty() {
            return Err(DiscoveryError::ServicesFailed {
                details: errors.join("; "),
            });
        }
        Ok(all_services.into_iter().collect())
    }

    /// 运行态展示用的 best-effort 服务来源映射：忽略失败子源，返回当前可用部分。
    async fn get_services_with_source(&self) -> DiscoveryResult<Vec<(String, String)>> {
        self.ensure_active()?;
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
}

#[async_trait]
impl DiscoveryClient for CompositeDiscoveryClient {
    async fn dispose(&self) -> DiscoveryResult<()> {
        self.lifecycle.shutdown().await;
        let entries = self.subscriptions.drain_entries();
        for (_, entry) in entries {
            entry.cancelled.store(true, Ordering::Release);
            entry.abort_aggregator();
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

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        loop {
            self.ensure_active()?;
            if let Some((entry, rx)) = self.subscriptions.get_and_subscribe(service_name) {
                if !entry.cancelled.load(Ordering::Acquire) {
                    entry.arm_cleanup();
                    return Ok(rx);
                }
                // 条目已被取消但仍留在表中时无法复用，摘除后重新初始化。
                self.subscriptions.remove_current(service_name, &entry);
                continue;
            }

            let entry = self
                .subscriptions
                .get_or_try_init(service_name, || async {
                    let clients = self.clients.load_full();
                    let applicable: Vec<Arc<dyn DiscoveryClient>> = clients
                        .iter()
                        .filter(|c| c.supports_service(service_name))
                        .cloned()
                        .collect();
                    let (raw_entry, cmd_rx) = ServiceWatchEntry::new(
                        applicable
                            .iter()
                            .map(|c| c.client_id().to_string())
                            .collect(),
                    );
                    let entry = Arc::new(raw_entry);
                    let init_guard = PendingEntryGuard {
                        entry: Arc::clone(&entry),
                        applicable: applicable.clone(),
                        service_name: service_name.to_string(),
                        committed: false,
                    };
                    let agg_handle =
                        super::spawn_service_aggregator_task(super::AggregatorTaskParams {
                            clients_ref: self.clients.clone(),
                            subscriptions: self.subscriptions.clone(),
                            shutdown: self.lifecycle.token(),
                            service_name: service_name.to_string(),
                            entry: entry.clone(),
                            cmd_rx,
                            metrics: self.metrics.clone(),
                        });
                    entry.set_aggregator_handle(agg_handle);

                    let reg_futures = applicable.iter().map(|client| {
                        let entry_ref = &entry;
                        async move {
                            self.register_one_source(client, service_name, entry_ref)
                                .await
                        }
                    });
                    let outcomes = join_all(reg_futures).await;

                    if !applicable.is_empty() && outcomes.iter().all(|ok| !ok) {
                        entry.cancelled.store(true, Ordering::Release);
                        entry.abort_aggregator();
                        return Err(DiscoveryError::from_anyhow(
                            "composite",
                            format!("监听服务 [{service_name}]"),
                            anyhow::anyhow!(
                                "复合服务发现客户端监听服务 [{}] 失败: 全部 {} 个适用子源初始拉取与订阅均失败",
                                service_name,
                                applicable.len()
                            ),
                        ));
                    }

                    entry.publish();
                    init_guard.commit();
                    Ok(entry)
                })
                .await
                .map_err(|error| error.with_source_id(self.client_id()))?;

            if self.lifecycle.is_cancelled() {
                if let Some(removed) = self.subscriptions.remove_current(service_name, &entry) {
                    removed.cancelled.store(true, Ordering::Release);
                    removed.abort_aggregator();
                } else {
                    entry.cancelled.store(true, Ordering::Release);
                    entry.abort_aggregator();
                }
                return Err(DiscoveryError::source_disposed(self.client_id()));
            }
            let Some(rx) = self
                .subscriptions
                .subscribe_if_current(service_name, &entry)
            else {
                continue;
            };
            if entry.cancelled.load(Ordering::Acquire) {
                self.subscriptions.remove_current(service_name, &entry);
                continue;
            }
            entry.arm_cleanup();
            return Ok(rx);
        }
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        let removed_entry = self.subscriptions.take_if_idle(service_name);

        if let Some(entry) = removed_entry {
            entry.cancelled.store(true, Ordering::Release);
            entry.abort_aggregator();
            let clients = self.clients.load_full();
            let applicable: Vec<Arc<dyn DiscoveryClient>> = clients
                .iter()
                .filter(|c| c.supports_service(service_name))
                .cloned()
                .collect();
            let svc = service_name.to_string();
            let _ = Self::fanout_with_timeout(&applicable, |c| {
                let svc = svc.clone();
                async move { c.unwatch_service(&svc).await }
            })
            .await;
        }
        Ok(())
    }
}
