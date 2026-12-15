use std::collections::HashMap;
use std::future::Future;
use std::mem;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::OnceCell;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::DiscoveryResult;
use crate::client::InstanceSnapshot;

/// 订阅条目需要向外暴露快照发送端，供注册表判断接收端是否全部释放。
pub(crate) trait WatchSender {
    /// 返回该订阅条目的快照广播发送端。
    fn sender(&self) -> &watch::Sender<InstanceSnapshot>;
}

type EntryCell<V> = Arc<OnceCell<Arc<V>>>;

/// 按服务名懒惰维护远端订阅的注册表。
///
/// # 设计原理（Why）
/// Nacos 与 Composite 都需要「首次订阅时并发安全地初始化一次、失败回滚、
/// 所有接收端释放后自动清理」这套状态机。将其收敛为泛型注册表后，二者只保留
/// 各自的条目类型与清理动作，避免重复维护 `HashMap<String, Arc<OnceCell<_>>>`。
///
/// # 并发约束
/// 锁只保护注册表映射本身，绝不跨 `.await` 持有；异步初始化在锁外执行，
/// 失败时再回到锁内按 `Arc::ptr_eq` 精确回滚，防止误删其他线程新建的条目。
pub(crate) struct SubscriptionRegistry<V> {
    entries: Mutex<HashMap<String, EntryCell<V>>>,
}

impl<V> SubscriptionRegistry<V> {
    /// 创建空注册表。
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// 在注册表锁内完成「取条目 + 建立接收端」，避免释放锁后条目被零接收端清理误摘。
    pub(crate) fn get_and_subscribe(
        &self,
        service_name: &str,
    ) -> Option<(Arc<V>, watch::Receiver<InstanceSnapshot>)>
    where
        V: WatchSender,
    {
        let entries = self.entries.lock();
        let entry = entries
            .get(service_name)
            .and_then(|cell| cell.get())
            .cloned()?;
        let rx = entry.sender().subscribe();
        Some((entry, rx))
    }

    /// 在注册表锁内确认条目仍为当前条目后建立接收端。
    pub(crate) fn subscribe_if_current(
        &self,
        service_name: &str,
        entry: &Arc<V>,
    ) -> Option<watch::Receiver<InstanceSnapshot>>
    where
        V: WatchSender,
    {
        let entries = self.entries.lock();
        let current = entries
            .get(service_name)
            .and_then(|cell| cell.get())
            .filter(|current| Arc::ptr_eq(current, entry))?;
        Some(current.sender().subscribe())
    }

    /// 返回全部已初始化条目（不携带服务名）。
    pub(crate) fn entries(&self) -> Vec<Arc<V>> {
        self.entries
            .lock()
            .values()
            .filter_map(|cell| cell.get().cloned())
            .collect()
    }

    /// 返回全部已初始化条目及其服务名。
    pub(crate) fn entries_with_services(&self) -> Vec<(String, Arc<V>)> {
        self.entries
            .lock()
            .iter()
            .filter_map(|(service, cell)| cell.get().map(|entry| (service.clone(), entry.clone())))
            .collect()
    }

    /// 摘除并返回全部已初始化条目，用于客户端销毁。
    pub(crate) fn drain_entries(&self) -> Vec<(String, Arc<V>)> {
        let drained = mem::take(&mut *self.entries.lock());
        drained
            .into_iter()
            .filter_map(|(service, cell)| cell.get().map(|entry| (service, entry.clone())))
            .collect()
    }

    /// 判断条目是否仍是注册表中该服务的当前条目。
    pub(crate) fn is_current(&self, service_name: &str, entry: &Arc<V>) -> bool {
        self.entries
            .lock()
            .get(service_name)
            .and_then(|cell| cell.get())
            .is_some_and(|current| Arc::ptr_eq(current, entry))
    }

    /// 并发安全地获取或初始化指定服务的订阅条目。
    ///
    /// # Errors
    /// 初始化失败时返回原始领域错误，并移除本次失败建立的空单元格。
    pub(crate) async fn get_or_try_init<F, Fut>(
        &self,
        service_name: &str,
        init: F,
    ) -> DiscoveryResult<Arc<V>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = DiscoveryResult<Arc<V>>>,
    {
        let cell = {
            let mut entries = self.entries.lock();
            entries
                .entry(service_name.to_string())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        };

        match cell.get_or_try_init(init).await {
            Ok(entry) => Ok(entry.clone()),
            Err(error) => {
                let mut entries = self.entries.lock();
                if entries
                    .get(service_name)
                    .is_some_and(|current| Arc::ptr_eq(current, &cell))
                {
                    entries.remove(service_name);
                }
                Err(error)
            }
        }
    }

    /// 在确认条目指针一致后强制摘除（用于条目已被取消但仍在表中的防御场景）。
    pub(crate) fn remove_current(&self, service_name: &str, entry: &Arc<V>) -> Option<Arc<V>> {
        let mut entries = self.entries.lock();
        let current = entries
            .get(service_name)
            .and_then(|cell| cell.get())
            .filter(|current| Arc::ptr_eq(current, entry))?;
        let _ = current;
        entries
            .remove(service_name)
            .and_then(|cell| cell.get().cloned())
    }

    /// 若指定服务的条目已无接收端，则摘除并返回该条目。
    pub(crate) fn take_if_idle(&self, service_name: &str) -> Option<Arc<V>>
    where
        V: WatchSender,
    {
        let mut entries = self.entries.lock();
        let idle = entries
            .get(service_name)
            .and_then(|cell| cell.get())
            .is_some_and(|entry| entry.sender().receiver_count() == 0);
        if !idle {
            return None;
        }
        entries
            .remove(service_name)
            .and_then(|cell| cell.get().cloned())
    }

    /// 在确认条目指针一致且已无接收端后摘除并返回该条目。
    pub(crate) fn remove_if_idle(&self, service_name: &str, entry: &Arc<V>) -> Option<Arc<V>>
    where
        V: WatchSender,
    {
        let mut entries = self.entries.lock();
        let current = entries
            .get(service_name)
            .and_then(|cell| cell.get())
            .filter(|current| Arc::ptr_eq(current, entry))?;
        if current.sender().receiver_count() > 0 {
            return None;
        }
        entries
            .remove(service_name)
            .and_then(|cell| cell.get().cloned())
    }

    /// 等待条目全部接收端释放后自动摘除；可选停机令牌用于打断等待。
    pub(crate) async fn wait_and_remove_idle(
        &self,
        service_name: &str,
        entry: &Arc<V>,
        shutdown: Option<&CancellationToken>,
    ) -> Option<Arc<V>>
    where
        V: WatchSender,
    {
        loop {
            match shutdown {
                Some(token) => {
                    tokio::select! {
                        _ = entry.sender().closed() => {}
                        _ = token.cancelled() => return None,
                    }
                }
                None => entry.sender().closed().await,
            }

            if let Some(removed) = self.remove_if_idle(service_name, entry) {
                return Some(removed);
            }
            if !self.is_current(service_name, entry) {
                return None;
            }
            // 等待期间可能有新接收端接入，重新等待其释放。
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DiscoveryError;

    #[derive(Debug)]
    struct TestEntry {
        tx: watch::Sender<InstanceSnapshot>,
    }

    impl TestEntry {
        fn new() -> Arc<Self> {
            let (tx, _rx) = watch::channel(Vec::new().into());
            Arc::new(Self { tx })
        }
    }

    impl WatchSender for TestEntry {
        fn sender(&self) -> &watch::Sender<InstanceSnapshot> {
            &self.tx
        }
    }

    fn init_error() -> DiscoveryError {
        DiscoveryError::OperationFailed {
            source_id: "test".to_string(),
            operation: "初始化订阅".to_string(),
            details: "测试注入失败".to_string(),
        }
    }

    #[tokio::test]
    async fn get_or_try_init_rolls_back_failed_entry() {
        let registry = SubscriptionRegistry::<TestEntry>::new();
        let error = registry
            .get_or_try_init("svc", || async { Err(init_error()) })
            .await
            .expect_err("初始化失败必须返回错误");

        assert!(matches!(error, DiscoveryError::OperationFailed { .. }));
        assert!(registry.entries().is_empty(), "失败后不得遗留空单元格");
    }

    #[tokio::test]
    async fn take_if_idle_keeps_entry_until_last_receiver_drops() {
        let registry = SubscriptionRegistry::<TestEntry>::new();
        let entry = registry
            .get_or_try_init("svc", || async { Ok(TestEntry::new()) })
            .await
            .expect("初始化应成功");
        let rx = entry.sender().subscribe();

        assert!(
            registry.take_if_idle("svc").is_none(),
            "仍有接收端时不得摘除"
        );
        drop(rx);
        let removed = registry.take_if_idle("svc").expect("无接收端后应可摘除");
        assert!(Arc::ptr_eq(&removed, &entry));
        assert!(registry.entries().is_empty());
    }

    #[tokio::test]
    async fn wait_and_remove_idle_observes_last_receiver_release() {
        let registry = Arc::new(SubscriptionRegistry::<TestEntry>::new());
        let entry = registry
            .get_or_try_init("svc", || async { Ok(TestEntry::new()) })
            .await
            .expect("初始化应成功");
        let rx = entry.sender().subscribe();

        let waiter = {
            let registry = registry.clone();
            let entry = entry.clone();
            tokio::spawn(async move { registry.wait_and_remove_idle("svc", &entry, None).await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "接收端未释放时等待任务不得完成");

        drop(rx);
        let removed = waiter
            .await
            .expect("等待任务不应 panic")
            .expect("接收端释放后应摘除条目");
        assert!(Arc::ptr_eq(&removed, &entry));
    }
}
