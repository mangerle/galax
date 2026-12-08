use std::collections::HashMap;

use parking_lot::Mutex;

use crate::InstanceSnapshot;
use crate::client::{DiscoveryCallback, SubscriptionToken};

/// 公共服务订阅管理中心（供 Static / DNS / Eureka 等发现源复用）。
///
/// 收敛原先各发现源重复实现的 `Mutex<HashMap<String, Vec<(SubscriptionToken, DiscoveryCallback)>>>`
/// 订阅表与身份精确退订逻辑，确保锁不跨回调持有，防止重入死锁。
#[derive(Default)]
pub(crate) struct SubscriptionHub {
    inner: Mutex<HashMap<String, Vec<(SubscriptionToken, DiscoveryCallback)>>>,
}

impl SubscriptionHub {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 注册服务订阅回调并返回精确退订句柄。
    pub(crate) fn subscribe(
        &self,
        service_name: &str,
        callback: DiscoveryCallback,
    ) -> SubscriptionToken {
        let token = SubscriptionToken::new();
        let mut guard = self.inner.lock();
        guard
            .entry(service_name.to_string())
            .or_default()
            .push((token, callback));
        token
    }

    /// 精确注销指定句柄的订阅；若该服务已无订阅者则清理空键。
    pub(crate) fn unsubscribe(&self, service_name: &str, token: &SubscriptionToken) {
        let mut guard = self.inner.lock();
        if let Some(list) = guard.get_mut(service_name) {
            list.retain(|(t, _)| t != token);
            if list.is_empty() {
                guard.remove(service_name);
            }
        }
    }

    /// 快照某个服务的全部活跃回调（锁外调用，避免死锁）。
    pub(crate) fn snapshot_for_service(&self, service_name: &str) -> Vec<DiscoveryCallback> {
        let guard = self.inner.lock();
        guard
            .get(service_name)
            .map(|list| list.iter().map(|(_, cb)| cb.clone()).collect())
            .unwrap_or_default()
    }

    /// 快照当前所有已订阅服务及其回调列表。
    pub(crate) fn snapshot_all(&self) -> Vec<(String, Vec<DiscoveryCallback>)> {
        let guard = self.inner.lock();
        guard
            .iter()
            .map(|(svc, list)| (svc.clone(), list.iter().map(|(_, cb)| cb.clone()).collect()))
            .collect()
    }

    /// 通知指定服务的全部订阅者（在锁外执行，零深拷贝共享快照）。
    pub(crate) fn notify_service(&self, service_name: &str, snapshot: &InstanceSnapshot) {
        let callbacks = self.snapshot_for_service(service_name);
        for cb in callbacks {
            cb(snapshot.clone());
        }
    }

    /// 清空全部订阅（用于客户端销毁）。
    pub(crate) fn clear(&self) {
        self.inner.lock().clear();
    }
}
