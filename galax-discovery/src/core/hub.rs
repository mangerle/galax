use std::collections::HashMap;

use parking_lot::Mutex;
use tokio::sync::watch;

use crate::client::InstanceSnapshot;
use crate::core::store::send_snapshot_if_changed;

#[derive(Default)]
struct WatchHubState {
    channels: HashMap<String, watch::Sender<InstanceSnapshot>>,
    closed: bool,
}

/// 快照型发现源的公共服务实例 `watch` 通道管理中心。
///
/// 按服务名懒惰维护单槽 `watch::Sender<InstanceSnapshot>`，接收端全部释放后自动
/// 惰性清理空键。Static、DNS、Eureka 等使用本地快照缓存与广播的源复用本结构。
/// `clear` 会将中心置为终态，此后 `watch` 拒绝创建新通道，防止 `dispose` 竞态下
/// 复活已删除的发现源。
#[derive(Default)]
pub(crate) struct WatchHub {
    state: Mutex<WatchHubState>,
}

impl WatchHub {
    /// 创建空的通道管理中心。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 订阅指定服务的快照流；通道中心已关闭时返回 `None`。
    pub(crate) fn watch(
        &self,
        service_name: &str,
        initial: InstanceSnapshot,
    ) -> Option<watch::Receiver<InstanceSnapshot>> {
        let mut state = self.state.lock();
        if state.closed {
            return None;
        }
        if let Some(tx) = state.channels.get(service_name) {
            if tx.receiver_count() > 0 {
                return Some(tx.subscribe());
            }
            let rx = tx.subscribe();
            send_snapshot_if_changed(tx, initial);
            return Some(rx);
        }
        let (tx, rx) = watch::channel(initial);
        state.channels.insert(service_name.to_string(), tx);
        Some(rx)
    }

    /// 向指定服务的活跃订阅者发布新快照；无接收者时清理对应条目。
    pub(crate) fn publish(&self, service_name: &str, snapshot: InstanceSnapshot) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        if let Some(tx) = state.channels.get(service_name) {
            if tx.receiver_count() == 0 {
                state.channels.remove(service_name);
            } else {
                send_snapshot_if_changed(tx, snapshot);
            }
        }
    }

    /// 主动摘除已无接收者的服务通道。
    ///
    /// 用于下游显式退订时立即释放死键；若仍有其他接收者则保持不变。
    pub(crate) fn unwatch(&self, service_name: &str) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        if state
            .channels
            .get(service_name)
            .is_some_and(|tx| tx.receiver_count() == 0)
        {
            state.channels.remove(service_name);
        }
    }

    /// 返回当前存在活跃订阅者的全部服务名称列表（仅供测试断言使用）。
    #[cfg(test)]
    pub(crate) fn active_services(&self) -> Vec<String> {
        let mut state = self.state.lock();
        state.channels.retain(|_, tx| tx.receiver_count() > 0);
        state.channels.keys().cloned().collect()
    }

    /// 清空全部通道并进入终态（客户端销毁后拒绝新订阅）。
    pub(crate) fn clear(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.channels.clear();
    }
}
