use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::{OnceCell, watch};
use tokio_util::sync::CancellationToken;

use crate::{InstanceSnapshot, ServiceInstance};

/// 将原始实例列表封装为共享只读快照 [`InstanceSnapshot`]。
pub(crate) fn to_snapshot(instances: Vec<ServiceInstance>) -> InstanceSnapshot {
    instances
        .into_iter()
        .map(Arc::new)
        .collect::<Vec<_>>()
        .into()
}

/// 将多服务实例映射批量转换为只读快照映射（供 Static / Eureka 等发现源共享）。
pub(crate) fn into_snapshot_map(
    raw: HashMap<String, Vec<ServiceInstance>>,
) -> HashMap<String, InstanceSnapshot> {
    raw.into_iter()
        .map(|(service, instances)| (service, to_snapshot(instances)))
        .collect()
}

/// 公共订阅清理检查：在加锁窗口内确认条目指针一致且已无接收端（`receiver_count() == 0`）后将其摘除并返回。
pub(crate) fn remove_unused_entry<V>(
    map: &Mutex<HashMap<String, Arc<OnceCell<Arc<V>>>>>,
    svc: &str,
    entry: &Arc<V>,
    tx: &watch::Sender<InstanceSnapshot>,
) -> Option<Arc<V>> {
    let mut guard = map.lock();
    let current = guard
        .get(svc)
        .and_then(|cell| cell.get())
        .filter(|current| Arc::ptr_eq(current, entry))?;
    if tx.receiver_count() > 0 {
        return None;
    }
    let _ = current;
    guard.remove(svc).and_then(|cell| cell.get().cloned())
}

/// 公共服务实例 `watch` 通道管理中心（供 Static / DNS / Eureka 等发现源复用）。
///
/// 按服务名懒惰维护单槽 `watch::Sender<InstanceSnapshot>`，接收端全部释放后自动惰性清理空键。
#[derive(Default)]
pub(crate) struct WatchHub {
    channels: Mutex<HashMap<String, watch::Sender<InstanceSnapshot>>>,
}

impl WatchHub {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 订阅指定服务的快照流；若尚无通道或原有通道已无接收者，则用 `initial` 初始化/刷新通道。
    pub(crate) fn watch(
        &self,
        service_name: &str,
        initial: InstanceSnapshot,
    ) -> watch::Receiver<InstanceSnapshot> {
        let mut guard = self.channels.lock();
        if let Some(tx) = guard.get(service_name) {
            if tx.receiver_count() > 0 {
                return tx.subscribe();
            }
            let rx = tx.subscribe();
            tx.send_replace(initial);
            return rx;
        }
        let (tx, rx) = watch::channel(initial);
        guard.insert(service_name.to_string(), tx);
        rx
    }

    /// 向指定服务的活跃订阅者发布新快照；无接收者时清理对应条目。
    pub(crate) fn publish(&self, service_name: &str, snapshot: InstanceSnapshot) {
        let mut guard = self.channels.lock();
        if let Some(tx) = guard.get(service_name) {
            if tx.receiver_count() == 0 {
                guard.remove(service_name);
            } else {
                tx.send_replace(snapshot);
            }
        }
    }

    /// 主动摘除已无接收者的服务通道。
    ///
    /// 用于下游显式退订时立即释放死键；若仍有其他接收者则保持不变。
    pub(crate) fn unwatch(&self, service_name: &str) {
        let mut guard = self.channels.lock();
        if guard
            .get(service_name)
            .is_some_and(|tx| tx.receiver_count() == 0)
        {
            guard.remove(service_name);
        }
    }

    /// 返回当前存在活跃订阅者的全部服务名称列表。
    pub(crate) fn active_services(&self) -> Vec<String> {
        let mut guard = self.channels.lock();
        guard.retain(|_, tx| tx.receiver_count() > 0);
        guard.keys().cloned().collect()
    }

    /// 清空全部通道（用于客户端销毁时通知消费端退出）。
    pub(crate) fn clear(&self) {
        self.channels.lock().clear();
    }
}

/// 公共订阅清理等待器：等待 `tx` 所有接收端释放（或收到停机取消信号），
/// 在加锁窗口内二次确认 `receiver_count() == 0` 且条目指针一致后将其从注册表移除并返回。
///
/// 供 `CompositeDiscoveryClient` 与 `NacosDiscoveryClient` 共享，消除重复的清理监控循环。
pub(crate) async fn wait_and_remove_unused_entry<V>(
    map: &Mutex<HashMap<String, Arc<OnceCell<Arc<V>>>>>,
    svc: &str,
    entry: &Arc<V>,
    tx: &watch::Sender<InstanceSnapshot>,
    shutdown: Option<&CancellationToken>,
) -> Option<Arc<V>> {
    loop {
        match shutdown {
            Some(token) => {
                tokio::select! {
                    _ = tx.closed() => {}
                    _ = token.cancelled() => return None,
                }
            }
            None => tx.closed().await,
        }

        if let Some(removed) = remove_unused_entry(map, svc, entry, tx) {
            return Some(removed);
        }
        let guard = map.lock();
        guard
            .get(svc)
            .and_then(|cell| cell.get())
            .filter(|current| Arc::ptr_eq(current, entry))?;
    }
}
