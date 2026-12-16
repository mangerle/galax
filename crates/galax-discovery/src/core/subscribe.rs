use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::future::join_all;
use tokio::sync::watch;

use super::Lifecycle;
use super::contracts::SubscribeBackend;
use super::registry::{SubscriptionRegistry, WatchSender};
use super::store::to_snapshot;
use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};

/// 订阅条目包装：在协议条目之外记录自动清理监控是否已启动。
struct ManagedEntry<E> {
    entry: E,
    cleanup_started: AtomicBool,
}

impl<E: WatchSender> WatchSender for ManagedEntry<E> {
    fn sender(&self) -> &watch::Sender<InstanceSnapshot> {
        self.entry.sender()
    }
}

/// 订阅型发现源运行时内核。
///
/// # 设计原理（Why）
/// Nacos 等推送型源的协议差异集中在「取数 + 订阅 + 退订」，而并发首建、
/// 失败回滚、零接收端自动清理、优雅停机是通用逻辑。本内核把这些通用逻辑
/// 与 `SubscribeBackend` 组合，新增订阅型源只需实现四个协议方法。
///
/// # 权衡
/// 内核要求后端返回的条目持有快照发送端；对于协议层无法提供实时推送、只能
/// 轮询的源，应使用快照型 `SourceCore` + `PullBackend`，不要强行套用本内核。
pub(crate) struct SubscribeSource<B: SubscribeBackend> {
    id: String,
    name: &'static str,
    backend: Arc<B>,
    subscriptions: Arc<SubscriptionRegistry<ManagedEntry<B::Entry>>>,
    lifecycle: Lifecycle,
}

impl<B: SubscribeBackend> SubscribeSource<B> {
    /// 构造订阅型发现源内核。
    pub(crate) fn new(id: String, name: &'static str, backend: Arc<B>) -> Self {
        Self {
            id,
            name,
            backend,
            subscriptions: Arc::new(SubscriptionRegistry::new()),
            lifecycle: Lifecycle::new(),
        }
    }

    /// 在首个接收端建立后启动零接收端自动退订监控。
    fn ensure_cleanup_monitor(&self, service_name: &str, entry: Arc<ManagedEntry<B::Entry>>) {
        if entry
            .cleanup_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let registry = self.subscriptions.clone();
        let backend = self.backend.clone();
        let id = self.id.clone();
        let name = self.name;
        let service = service_name.to_string();
        let shutdown = self.lifecycle.token();
        self.lifecycle.spawn(async move {
            let Some(removed) = registry
                .wait_and_remove_idle(&service, &entry, Some(&shutdown))
                .await
            else {
                return;
            };
            match backend
                .unsubscribe(&service, &removed.entry)
                .await
                .map_err(|error| error.with_source_id(&id))
            {
                Ok(()) => log::debug!("{} 源 [{}] 服务 [{}] 自动退订完成", name, id, service),
                Err(error) => log::warn!(
                    "{} 源 [{}] 服务 [{}] 自动退订失败: {:?}",
                    name,
                    id,
                    service,
                    error
                ),
            }
        });
    }

    /// 拒绝已停机发现源的后续操作。
    fn ensure_active(&self) -> DiscoveryResult<()> {
        if self.lifecycle.is_cancelled() {
            return Err(DiscoveryError::source_disposed(&self.id));
        }
        Ok(())
    }

    /// 清理停机竞态下已经建立的远端订阅。
    async fn discard_subscription(&self, service_name: &str, entry: &Arc<ManagedEntry<B::Entry>>) {
        let removed = self.subscriptions.remove_current(service_name, entry);
        let target = removed.unwrap_or_else(|| entry.clone());
        if let Err(error) = self
            .backend
            .unsubscribe(service_name, &target.entry)
            .await
            .map_err(|error| error.with_source_id(&self.id))
        {
            log::warn!(
                "{} 源 [{}] 停机清理订阅 [{}] 失败: {:?}",
                self.name,
                self.id,
                service_name,
                error
            );
        }
    }
}

#[async_trait]
impl<B: SubscribeBackend> DiscoveryQuery for SubscribeSource<B> {
    fn client_name(&self) -> &str {
        self.name
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        self.ensure_active()?;
        self.backend
            .fetch_service(service_name)
            .await
            .map_err(|error| error.with_source_id(&self.id))
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        self.ensure_active()?;
        self.backend
            .list_services()
            .await
            .map_err(|error| error.with_source_id(&self.id))
    }
}

#[async_trait]
impl<B: SubscribeBackend> DiscoveryClient for SubscribeSource<B> {
    async fn dispose(&self) -> DiscoveryResult<()> {
        self.lifecycle.shutdown().await;
        let entries = self.subscriptions.drain_entries();
        if entries.is_empty() {
            return Ok(());
        }
        log::info!(
            "{} 源 [{}] dispose:取消 {} 个订阅",
            self.name,
            self.id,
            entries.len()
        );
        let tasks = entries.into_iter().map(|(service, entry)| {
            let backend = self.backend.clone();
            let id = self.id.clone();
            let name = self.name;
            async move {
                if let Err(error) = backend
                    .unsubscribe(&service, &entry.entry)
                    .await
                    .map_err(|error| error.with_source_id(&id))
                {
                    log::warn!(
                        "{} 源 [{}] 取消订阅 [{}] 返回错误: {:?}",
                        name,
                        id,
                        service,
                        error
                    );
                }
            }
        });
        join_all(tasks).await;
        Ok(())
    }

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        loop {
            self.ensure_active()?;
            if let Some((entry, rx)) = self.subscriptions.get_and_subscribe(service_name) {
                self.ensure_cleanup_monitor(service_name, entry);
                return Ok(rx);
            }

            let backend = self.backend.clone();
            let service = service_name.to_string();
            let id = self.id.clone();
            let entry = self
                .subscriptions
                .get_or_try_init(service_name, || {
                    let backend = backend;
                    let service = service;
                    let id = id;
                    async move {
                        let initial = backend
                            .fetch_service(&service)
                            .await
                            .map_err(|error| error.with_source_id(&id))?;
                        let (tx, _rx) = watch::channel(to_snapshot(initial));
                        let entry = backend
                            .subscribe(&service, tx)
                            .await
                            .map_err(|error| error.with_source_id(&id))?;
                        Ok(Arc::new(ManagedEntry {
                            entry,
                            cleanup_started: AtomicBool::new(false),
                        }))
                    }
                })
                .await
                .map_err(|error| error.with_source_id(&self.id))?;

            if self.lifecycle.is_cancelled() {
                self.discard_subscription(service_name, &entry).await;
                return Err(DiscoveryError::source_disposed(&self.id));
            }
            let Some(rx) = self
                .subscriptions
                .subscribe_if_current(service_name, &entry)
            else {
                continue;
            };
            self.ensure_cleanup_monitor(service_name, entry);
            return Ok(rx);
        }
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        if self.lifecycle.is_cancelled() {
            return Ok(());
        }
        if let Some(entry) = self.subscriptions.take_if_idle(service_name)
            && let Err(error) = self
                .backend
                .unsubscribe(service_name, &entry.entry)
                .await
                .map_err(|error| error.with_source_id(&self.id))
        {
            log::warn!(
                "{} 源 [{}] 显式退订服务 [{}] 失败: {:?}",
                self.name,
                self.id,
                service_name,
                error
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use super::*;

    #[derive(Default)]
    struct TestBackend {
        unsubscribes: AtomicUsize,
    }

    struct TestEntry {
        tx: watch::Sender<InstanceSnapshot>,
    }

    impl WatchSender for TestEntry {
        fn sender(&self) -> &watch::Sender<InstanceSnapshot> {
            &self.tx
        }
    }

    #[async_trait]
    impl SubscribeBackend for TestBackend {
        type Entry = TestEntry;

        async fn fetch_service(
            &self,
            _service_name: &str,
        ) -> DiscoveryResult<Vec<ServiceInstance>> {
            Ok(Vec::new())
        }

        async fn list_services(&self) -> DiscoveryResult<Vec<String>> {
            Ok(vec!["svc".to_string()])
        }

        async fn subscribe(
            &self,
            _service_name: &str,
            tx: watch::Sender<InstanceSnapshot>,
        ) -> DiscoveryResult<Self::Entry> {
            Ok(TestEntry { tx })
        }

        async fn unsubscribe(
            &self,
            _service_name: &str,
            _entry: &Self::Entry,
        ) -> DiscoveryResult<()> {
            self.unsubscribes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[tokio::test]
    async fn subscribe_source_initializes_and_reuses_entry() {
        let source =
            SubscribeSource::new("s1".to_string(), "Test", Arc::new(TestBackend::default()));
        let rx1 = source.watch_service("svc").await.expect("首次订阅应成功");
        let rx2 = source.watch_service("svc").await.expect("复用订阅应成功");
        assert_eq!(
            source.get_services().await.unwrap(),
            vec!["svc".to_string()]
        );
        drop(rx1);
        drop(rx2);
        source.unwatch_service("svc").await.expect("退订应成功");
        assert!(source.subscriptions.entries().is_empty());
    }

    #[tokio::test]
    async fn dispose_is_terminal_for_watch_and_query() {
        let source =
            SubscribeSource::new("s1".to_string(), "Test", Arc::new(TestBackend::default()));
        let _rx = source.watch_service("svc").await.expect("首次订阅应成功");
        source.dispose().await.expect("停机应成功");

        assert!(
            source.watch_service("svc").await.is_err(),
            "停机后不得重新建立订阅"
        );
        assert!(source.get_instances("svc").await.is_err());
        assert!(source.get_services().await.is_err());
    }

    #[tokio::test]
    async fn last_receiver_drop_triggers_auto_unsubscribe() {
        let backend = Arc::new(TestBackend::default());
        let source = SubscribeSource::new("s1".to_string(), "Test", backend.clone());
        let rx = source.watch_service("svc").await.expect("首次订阅应成功");
        drop(rx);

        tokio::time::timeout(Duration::from_secs(1), async {
            while backend.unsubscribes.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("最后接收端释放后应自动退订");
    }
}
