use crate::DiscoveryClient;
use crate::client::InstanceSnapshot;
use crate::core::registry::WatchSender;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

/// 单服务聚合转发协程的控制指令。
pub(crate) enum WatchSourceCmd {
    Add {
        cid: String,
        client: Arc<dyn DiscoveryClient>,
        rx: watch::Receiver<InstanceSnapshot>,
    },
    Remove {
        cid: String,
    },
    /// 首个外部接收端订阅建立后，激活零接收端自动回收监控。
    ArmCleanup,
}

/// 受单一互斥锁保护的聚合快照状态，消除 `cache` 与 `order` 双锁嵌套及锁序风险。
pub(crate) struct WatchState {
    /// 各子发现源实例快照缓存: client_id -> InstanceSnapshot
    pub cache: BTreeMap<String, InstanceSnapshot>,
    /// 子发现源配置序（决定实例去重时的首源胜出优先级）
    pub order: Vec<String>,
}

/// 单个服务的聚合 watch 订阅上下文。
///
/// 维护各子发现源的最近快照缓存、配置序优先级、转发任务句柄与唯一广播通道 `watch::Sender`，
/// 多个调用方通过 `tx.subscribe()` 共享同一上游聚合流，避免重复建连与回调循环引用。
pub(crate) struct ServiceWatchEntry {
    /// 聚合实例快照广播发送端（单槽最新值覆写，天然背压安全）
    pub tx: watch::Sender<InstanceSnapshot>,
    /// 受单锁保护的子源缓存与配置序状态
    pub state: Mutex<WatchState>,
    /// 向单服务聚合转发协程投递子源增删指令的有界通道（容量 64）
    pub cmd_tx: mpsc::Sender<WatchSourceCmd>,
    /// 单服务唯一聚合转发任务句柄
    pub aggregator_handle: Mutex<Option<JoinHandle<()>>>,
    /// 条目取消标记（回滚或 dispose 时置为 true）
    pub cancelled: Arc<AtomicBool>,
    /// 是否已发送 ArmCleanup 指令激活零接收端自动回收，避免重复发送。
    cleanup_armed: AtomicBool,
}

impl WatchSender for ServiceWatchEntry {
    fn sender(&self) -> &watch::Sender<InstanceSnapshot> {
        &self.tx
    }
}

impl ServiceWatchEntry {
    /// 创建服务聚合 watch 条目及对应的控制指令接收端。
    pub fn new(order: Vec<String>) -> (Self, mpsc::Receiver<WatchSourceCmd>) {
        let initial: InstanceSnapshot = Vec::new().into();
        let (tx, _rx) = watch::channel(initial);
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let entry = Self {
            tx,
            state: Mutex::new(WatchState {
                cache: BTreeMap::new(),
                order,
            }),
            cmd_tx,
            aggregator_handle: Mutex::new(None),
            cancelled: Arc::new(AtomicBool::new(false)),
            cleanup_armed: AtomicBool::new(false),
        };
        (entry, cmd_rx)
    }

    /// 写入指定子发现源的最新快照。
    #[inline]
    pub fn insert_snapshot(&self, client_id: String, snapshot: InstanceSnapshot) {
        self.state.lock().cache.insert(client_id, snapshot);
    }

    /// 确保指定子发现源已记录在优先级顺序列表中。
    #[inline]
    pub fn ensure_order(&self, client_id: &str) {
        let mut guard = self.state.lock();
        if !guard.order.iter().any(|x| x == client_id) {
            guard.order.push(client_id.to_string());
        }
    }

    /// 仅移除指定子源缓存快照（保留优先级顺序，用于同 ID 客户端替换）。
    #[inline]
    pub fn remove_cached_snapshot(&self, client_id: &str) {
        self.state.lock().cache.remove(client_id);
    }

    /// 从优先级顺序和缓存中同时移除指定子源，并返回此前是否存在缓存。
    #[inline]
    pub fn remove_source(&self, client_id: &str) -> bool {
        let mut guard = self.state.lock();
        guard.order.retain(|x| x != client_id);
        guard.cache.remove(client_id).is_some()
    }

    /// 合并所有子发现源缓存的实例快照（按配置序首源胜出、按 instance_id 去重）并推送最新快照。
    /// 原子合并所有子发现源缓存的实例快照并推送最新值。
    ///
    /// 在同一把 `state` 锁内完成合并与 `send_replace`，消除并发线程乱序覆盖新快照的竞态。
    pub fn publish(&self) {
        let guard = self.state.lock();
        let merged = Self::merge_locked(&guard);
        self.tx.send_replace(merged);
    }

    /// 按配置序合并各子发现源缓存快照（单源 O(1) 零分配直出，多源零字符串克隆去重）。
    fn merge_locked(guard: &WatchState) -> InstanceSnapshot {
        if guard.cache.len() == 1
            && let Some(only) = guard.cache.values().next()
        {
            return only.clone();
        }
        let total: usize = guard.cache.values().map(|v| v.len()).sum();
        let mut merged = Vec::with_capacity(total);
        let mut seen_ids: HashSet<&str> = HashSet::with_capacity(total);

        for cid in &guard.order {
            if let Some(insts) = guard.cache.get(cid) {
                for inst in insts.iter() {
                    if seen_ids.insert(inst.instance_id.as_str()) {
                        merged.push(inst.clone());
                    }
                }
            }
        }
        // 兜底：若存在尚未登记到 order 的子源缓存，按 client_id 字典序追加
        for (cid, insts) in &guard.cache {
            if !guard.order.iter().any(|x| x == cid) {
                for inst in insts.iter() {
                    if seen_ids.insert(inst.instance_id.as_str()) {
                        merged.push(inst.clone());
                    }
                }
            }
        }
        merged.into()
    }

    /// 在外部调用方建立首个 `watch::Receiver` 后，通知聚合协程激活零接收端自动回收。
    pub fn arm_cleanup(&self) {
        if self
            .cleanup_armed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            let _ = self.cmd_tx.try_send(WatchSourceCmd::ArmCleanup);
        }
    }

    /// 挂载单服务聚合转发协程句柄。
    pub fn set_aggregator_handle(&self, handle: JoinHandle<()>) {
        *self.aggregator_handle.lock() = Some(handle);
    }

    /// 通知聚合转发协程接入新的子源 watch 流。
    pub async fn push_source(
        &self,
        cid: String,
        client: Arc<dyn crate::client::DiscoveryClient>,
        rx: watch::Receiver<InstanceSnapshot>,
    ) {
        let _ = self
            .cmd_tx
            .send(WatchSourceCmd::Add { cid, client, rx })
            .await;
    }

    /// 通知聚合转发协程移除指定子源（若通道已满或关闭则安全忽略，旧源推送会因 `is_client_current` 自动丢弃）。
    pub fn remove_source_forwarder(&self, client_id: &str) {
        let _ = self.cmd_tx.try_send(WatchSourceCmd::Remove {
            cid: client_id.to_string(),
        });
    }

    /// 中止当前服务的聚合转发任务。
    pub fn abort_aggregator(&self) {
        if let Some(handle) = self.aggregator_handle.lock().take() {
            handle.abort();
        }
    }
}
