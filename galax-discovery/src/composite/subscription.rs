use crate::client::InstanceSnapshot;
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;
use tokio::task::JoinHandle;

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
    /// 每个子源的 watch 转发任务句柄: (client_id, JoinHandle)
    pub forwarders: Mutex<Vec<(String, JoinHandle<()>)>>,
    /// 条目取消标记（回滚或 dispose 时置为 true）
    pub cancelled: Arc<AtomicBool>,
    /// 是否已启动接收端关闭监控，避免重复派生清理任务。
    pub cleanup_started: AtomicBool,
}

impl ServiceWatchEntry {
    /// 创建服务聚合 watch 条目。
    pub fn new(order: Vec<String>) -> Self {
        let initial: InstanceSnapshot = Vec::new().into();
        let (tx, _rx) = watch::channel(initial);
        Self {
            tx,
            state: Mutex::new(WatchState {
                cache: BTreeMap::new(),
                order,
            }),
            forwarders: Mutex::new(Vec::new()),
            cancelled: Arc::new(AtomicBool::new(false)),
            cleanup_started: AtomicBool::new(false),
        }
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
    pub fn publish(&self) {
        let merged = self.merge_cache();
        self.tx.send_replace(merged);
    }

    /// 按配置序合并各子发现源缓存快照（零字符串克隆去重）。
    pub fn merge_cache(&self) -> InstanceSnapshot {
        let guard = self.state.lock();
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

    /// 尝试标记清理监控已启动。
    pub fn try_start_cleanup_monitor(&self) -> bool {
        self.cleanup_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// 中止指定子客户端对应的全部转发任务。
    pub fn abort_client_forwarders(&self, client_id: &str) {
        let mut forwarders = self.forwarders.lock();
        let mut idx = 0;
        while idx < forwarders.len() {
            if forwarders[idx].0 == client_id {
                let (_, handle) = forwarders.remove(idx);
                handle.abort();
            } else {
                idx += 1;
            }
        }
    }

    /// 中止所有子源转发任务。
    pub fn abort_all_forwarders(&self) {
        let mut forwarders = self.forwarders.lock();
        for (_, handle) in forwarders.drain(..) {
            handle.abort();
        }
    }
}
