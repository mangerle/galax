use super::{CompositeDiscoveryClient, ServiceWatchEntry};
use crate::ServiceInstance;
use crate::client::{DiscoveryClient, InstanceSnapshot};
use crate::{DiscoveryError, DiscoveryResult};
use async_trait::async_trait;
use futures::future::join_all;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::watch;

#[async_trait]
impl DiscoveryClient for CompositeDiscoveryClient {
    fn client_name(&self) -> &str {
        "Composite"
    }

    fn client_id(&self) -> &str {
        "composite"
    }

    async fn dispose(&self) -> DiscoveryResult<()> {
        self.shutdown_token.cancel();
        self.retry_tasks.lock().abort_all();

        let entries: Vec<Arc<ServiceWatchEntry>> = {
            let mut map = self.subscriptions.lock();
            map.drain()
                .filter_map(|(_, cell)| cell.get().cloned())
                .collect()
        };
        for entry in entries {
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

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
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

    async fn get_services_with_source(&self) -> DiscoveryResult<Vec<(String, String)>> {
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

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        loop {
            // 在持有 `subscriptions` 锁窗口内完成 `tx.subscribe()`，防止释放锁后、建立接收端前
            // 被零接收端自动回收任务误摘除条目导致返回失效通道。
            let cell = {
                let mut map = self.subscriptions.lock();
                if let Some(cell) = map.get(service_name)
                    && let Some(entry) = cell.get()
                    && !entry.cancelled.load(Ordering::Acquire)
                {
                    let rx = entry.tx.subscribe();
                    entry.arm_cleanup();
                    return Ok(rx);
                }
                map.entry(service_name.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                    .clone()
            };

            let res = cell
                .get_or_try_init(|| async {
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
                    let agg_handle =
                        super::spawn_service_aggregator_task(super::AggregatorTaskParams {
                            clients_ref: self.clients.clone(),
                            subscriptions: self.subscriptions.clone(),
                            shutdown: self.shutdown_token.clone(),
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
                        return Err(anyhow::anyhow!(
                            "复合服务发现客户端监听服务 [{}] 失败: 全部 {} 个适用子源初始拉取与订阅均失败",
                            service_name,
                            applicable.len()
                        ));
                    }

                    entry.publish();
                    Ok(entry)
                })
                .await;

            match res {
                Ok(entry) => {
                    let map = self.subscriptions.lock();
                    if map
                        .get(service_name)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &cell))
                        && !entry.cancelled.load(Ordering::Acquire)
                    {
                        let rx = entry.tx.subscribe();
                        entry.arm_cleanup();
                        return Ok(rx);
                    }
                }
                Err(e) => {
                    let mut map = self.subscriptions.lock();
                    if map
                        .get(service_name)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &cell))
                    {
                        map.remove(service_name);
                    }
                    return Err(DiscoveryError::from_anyhow(
                        "composite",
                        format!("监听服务 [{service_name}]"),
                        e,
                    ));
                }
            }
        }
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        let removed_entry = {
            let mut map = self.subscriptions.lock();
            let should_remove = map
                .get(service_name)
                .and_then(|cell| cell.get())
                .is_some_and(|entry| entry.tx.receiver_count() == 0);
            if should_remove {
                map.remove(service_name).and_then(|c| c.get().cloned())
            } else {
                None
            }
        };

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
