//! 服务发现统一运行时内核。
//!
//! 快照型发现源（Static、DNS、Eureka）共享同一套权威快照、watch 广播、
//! 周期刷新与生命周期管理；具体协议差异只保留在 [`PullBackend`] 实现中。
//! 订阅型发现源（Nacos）复用 [`registry::SubscriptionRegistry`] 与生命周期管理器。

mod backoff;
mod contracts;
mod driver;
pub(crate) mod hub;
mod lifecycle;
pub(crate) mod registry;
pub(crate) mod store;
mod subscribe;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::watch;

pub(crate) use contracts::{
    PullBackend, PullOutcome, ServiceNamePolicy, ServiceScope, SubscribeBackend,
};
pub(crate) use lifecycle::Lifecycle;
pub(crate) use subscribe::SubscribeSource;

use crate::client::{DiscoveryClient, DiscoveryQuery, InstanceSnapshot};
use crate::{DiscoveryError, DiscoveryResult, ServiceInstance};
use hub::WatchHub;
use store::SnapshotStore;

/// 快照型发现源运行时内核。
///
/// # 设计原理（Why）
/// 将「实例如何进入系统」与「实例如何缓存、比较、广播、停机」分离：Static 由
/// 控制面调用 [`apply_all`](Self::apply_all) 推送；DNS/Eureka 由 [`PullBackend`]
/// 定时拉取；两者共用同一快照仓库与 watch 广播逻辑。新增快照型发现源只需实现
/// 一次拉取并选择是否启用轮询，无需再手写缓存、差异比较、订阅通道与停机流程。
///
/// # 权衡
/// 内核只支持「全量实例表」进入方式，单服务 DNS 通过 [`ServiceScope::Single`]
/// 适配；Nacos 这类按服务远端订阅的源不强行套用本内核，而是复用其生命周期与
/// 订阅注册表，避免把推送订阅塞进拉取模型造成语义扭曲。
pub(crate) struct SourceCore {
    id: String,
    name: &'static str,
    scope: ServiceScope,
    normalizer: ServiceNamePolicy,
    pub(crate) store: SnapshotStore,
    pub(crate) hub: WatchHub,
    pub(crate) lifecycle: Lifecycle,
    backend: Option<Arc<dyn PullBackend>>,
    /// 是否已完成过至少一次成功拉取（含合法的空结果）。
    ready: AtomicBool,
    /// 串行化首次就绪拉取与周期拉取，避免同一源并发重复请求。
    refresh_lock: tokio::sync::Mutex<()>,
}

impl SourceCore {
    /// 构造推送型（Static）发现源内核。
    pub(crate) fn new_manual(
        id: String,
        name: &'static str,
        scope: ServiceScope,
        normalizer: ServiceNamePolicy,
        initial: HashMap<String, Vec<ServiceInstance>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            name,
            scope,
            normalizer,
            store: SnapshotStore::new(initial),
            hub: WatchHub::new(),
            lifecycle: Lifecycle::new(),
            backend: None,
            ready: AtomicBool::new(true),
            refresh_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// 构造拉取型发现源内核，执行一次初始拉取并按需启动周期刷新。
    ///
    /// 初始拉取失败不会使构造失败：网关应允许单个发现源暂时不可达，首次订阅时
    /// 会再尝试一次，失败则由 Composite 的首拉重试接管。
    pub(crate) async fn new_pull(
        id: String,
        name: &'static str,
        scope: ServiceScope,
        normalizer: ServiceNamePolicy,
        backend: Arc<dyn PullBackend>,
        interval: Option<Duration>,
    ) -> Arc<Self> {
        let core = Arc::new(Self {
            id,
            name,
            scope,
            normalizer,
            store: SnapshotStore::empty(),
            hub: WatchHub::new(),
            lifecycle: Lifecycle::new(),
            backend: Some(backend),
            ready: AtomicBool::new(false),
            refresh_lock: tokio::sync::Mutex::new(()),
        });

        match core.refresh().await {
            Ok(()) => log::info!(
                "{} 发现源 [id={}] 初始拉取成功，当前服务数: {}",
                core.name,
                core.id,
                core.store.services().len()
            ),
            Err(error) => log::warn!(
                "{} 发现源 [id={}] 初始拉取失败，等待周期刷新或首次订阅时重试: {:?}",
                core.name,
                core.id,
                error
            ),
        }

        if let Some(interval) = interval.filter(|interval| !interval.is_zero()) {
            driver::spawn_polling_task(&core, interval);
        }
        core
    }

    /// 返回发现源 ID。
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// 执行一次拉取并提交快照。
    ///
    /// # Errors
    /// 后端拉取失败或发现源已停机时返回领域错误；失败不会清空已有快照。
    pub(crate) async fn refresh(&self) -> DiscoveryResult<()> {
        self.ensure_active()?;
        if self.backend.is_none() {
            return Ok(());
        }
        let _guard = self.refresh_lock.lock().await;
        self.ensure_active()?;
        self.pull_locked().await
    }

    /// 全量替换实例表并推送变化服务（供 Static 配置热更新调用）。
    pub(crate) fn apply_all(&self, raw: HashMap<String, Vec<ServiceInstance>>) {
        if self.lifecycle.is_cancelled() {
            log::warn!("{} 发现源 [id={}] 已停机，忽略配置更新", self.name, self.id);
            return;
        }
        let changed = self.store.apply_all(raw);
        self.publish_changed(&changed);
    }

    /// 拒绝已停机发现源的后续操作。
    fn ensure_active(&self) -> DiscoveryResult<()> {
        if self.lifecycle.is_cancelled() {
            return Err(DiscoveryError::source_disposed(&self.id));
        }
        Ok(())
    }

    /// 首次订阅前确保已经完成过一次成功拉取。
    async fn ensure_ready(&self) -> DiscoveryResult<()> {
        if self.ready.load(Ordering::Acquire) || !self.store.is_empty() {
            return Ok(());
        }
        let _guard = self.refresh_lock.lock().await;
        if self.ready.load(Ordering::Acquire) || !self.store.is_empty() {
            return Ok(());
        }
        self.pull_locked().await
    }

    /// 在已持有刷新锁的前提下执行一次后端拉取。
    async fn pull_locked(&self) -> DiscoveryResult<()> {
        let Some(backend) = &self.backend else {
            return Ok(());
        };
        match backend
            .pull()
            .await
            .map_err(|error| error.with_source_id(&self.id))?
        {
            PullOutcome::Unchanged => {
                self.ready.store(true, Ordering::Release);
            }
            PullOutcome::Updated(raw) => {
                self.ready.store(true, Ordering::Release);
                let changed = self.store.apply_all(raw);
                self.publish_changed(&changed);
            }
        }
        Ok(())
    }

    /// 仅向活跃订阅者推送发生变化的服务。
    fn publish_changed(&self, changed: &[String]) {
        for service_name in changed {
            self.hub
                .publish(service_name, self.store.snapshot_for(service_name));
        }
    }
}

#[async_trait]
impl DiscoveryQuery for SourceCore {
    fn client_name(&self) -> &str {
        self.name
    }

    fn client_id(&self) -> &str {
        &self.id
    }

    async fn get_instances(&self, service_name: &str) -> DiscoveryResult<Vec<ServiceInstance>> {
        self.ensure_active()?;
        let service = self.normalizer.normalize(service_name);
        if !self.scope.contains(service.as_ref()) {
            return Ok(Vec::new());
        }
        Ok(self.store.get_instances(service.as_ref()))
    }

    async fn get_services(&self) -> DiscoveryResult<Vec<String>> {
        self.ensure_active()?;
        if let Some(service) = self.scope.single_name() {
            return Ok(vec![service.to_string()]);
        }
        Ok(self.store.services())
    }
}

#[async_trait]
impl DiscoveryClient for SourceCore {
    async fn dispose(&self) -> DiscoveryResult<()> {
        self.lifecycle.shutdown().await;
        self.hub.clear();
        log::info!(
            "{} 发现源 [id={}] 后台任务已停止，订阅通道已清空",
            self.name,
            self.id
        );
        Ok(())
    }

    fn supports_service(&self, service_name: &str) -> bool {
        let service = self.normalizer.normalize(service_name);
        self.scope.contains(service.as_ref())
    }

    async fn watch_service(
        &self,
        service_name: &str,
    ) -> DiscoveryResult<watch::Receiver<InstanceSnapshot>> {
        self.ensure_active()?;
        let service = self.normalizer.normalize(service_name);
        if !self.scope.contains(service.as_ref()) {
            let only = self.scope.single_name().unwrap_or_default();
            return Err(DiscoveryError::OperationFailed {
                source_id: self.id.clone(),
                operation: "订阅服务".to_string(),
                details: format!(
                    "{} 源仅服务 [service={}],拒绝服务名 [{}] 的订阅",
                    self.name, only, service_name
                ),
            });
        }
        self.ensure_ready().await?;
        self.ensure_active()?;
        self.hub
            .watch(service.as_ref(), self.store.snapshot_for(service.as_ref()))
            .ok_or_else(|| DiscoveryError::source_disposed(&self.id))
    }

    async fn unwatch_service(&self, service_name: &str) -> DiscoveryResult<()> {
        if self.lifecycle.is_cancelled() {
            return Ok(());
        }
        let service = self.normalizer.normalize(service_name);
        self.hub.unwatch(service.as_ref());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use parking_lot::Mutex;

    use super::*;

    struct MockPullBackend {
        instances: Mutex<Vec<ServiceInstance>>,
        fail_remaining: AtomicUsize,
    }

    impl MockPullBackend {
        fn new(instances: Vec<ServiceInstance>, fail_remaining: usize) -> Self {
            Self {
                instances: Mutex::new(instances),
                fail_remaining: AtomicUsize::new(fail_remaining),
            }
        }
    }

    #[async_trait]
    impl PullBackend for MockPullBackend {
        async fn pull(&self) -> DiscoveryResult<PullOutcome> {
            let failed = self
                .fail_remaining
                .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok();
            if failed {
                return Err(DiscoveryError::OperationFailed {
                    source_id: "wrong-source".to_string(),
                    operation: "测试拉取".to_string(),
                    details: "测试注入失败".to_string(),
                });
            }
            let mut map = HashMap::new();
            map.insert("svc".to_string(), self.instances.lock().clone());
            Ok(PullOutcome::Updated(map))
        }
    }

    fn instance(id: &str) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: "svc".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            metadata: HashMap::new(),
            weight: 100,
            sni_host: None,
        }
    }

    async fn build_core(backend: MockPullBackend) -> Arc<SourceCore> {
        SourceCore::new_pull(
            "mock".to_string(),
            "Mock",
            ServiceScope::All,
            ServiceNamePolicy::Identity,
            Arc::new(backend),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn initial_pull_populates_store_and_watch_snapshot() {
        let core = build_core(MockPullBackend::new(vec![instance("1")], 0)).await;

        assert_eq!(
            core.get_instances("svc").await.unwrap().len(),
            1,
            "初始拉取后应可直接查询实例"
        );
        let rx = core.watch_service("svc").await.expect("订阅应成功");
        assert_eq!(rx.borrow().len(), 1, "订阅应返回初始快照");
    }

    #[tokio::test]
    async fn watch_retries_once_after_initial_pull_failure() {
        let core = build_core(MockPullBackend::new(vec![instance("1")], 1)).await;
        assert!(
            core.get_instances("svc").await.unwrap().is_empty(),
            "初始拉取失败时查询结果为空"
        );

        let rx = core
            .watch_service("svc")
            .await
            .expect("首次订阅应触发一次重试并成功");
        assert_eq!(rx.borrow().len(), 1);
    }

    #[tokio::test]
    async fn dispose_is_terminal_for_watch_and_query() {
        let core = build_core(MockPullBackend::new(vec![instance("1")], 0)).await;
        core.dispose().await.expect("停机应成功");

        let watch_error = core
            .watch_service("svc")
            .await
            .expect_err("停机后不得重新建立订阅");
        assert!(matches!(
            watch_error,
            DiscoveryError::OperationFailed { .. }
        ));
        assert!(
            core.get_instances("svc").await.is_err(),
            "停机后查询必须返回错误而不是陈旧快照"
        );
        assert!(core.get_services().await.is_err());
    }

    #[tokio::test]
    async fn watch_returns_error_when_source_still_unavailable() {
        let core = build_core(MockPullBackend::new(vec![], usize::MAX)).await;
        let error = core
            .watch_service("svc")
            .await
            .expect_err("持续不可达时必须返回错误，交由 Composite 重试");
        match error {
            DiscoveryError::OperationFailed { source_id, .. } => {
                assert_eq!(source_id, "mock", "错误必须归属到配置源 ID");
            }
            other => panic!("错误变体不符合预期: {other:?}"),
        }
    }
}
