use crate::ServiceInstance;
use crate::client::{DiscoveryCallback, InstanceSnapshot, SubscriptionToken};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// 单服务的订阅上下文:各子源最新实例快照 cache + 合并回调。
pub(crate) struct ServiceSubscription {
    /// 本次订阅的身份句柄:subscribe 返回给调用方,unsubscribe 按此精确注销。
    pub(crate) token: SubscriptionToken,
    /// client_id -> 最新不可变实例快照
    pub(crate) cache: Mutex<BTreeMap<String, InstanceSnapshot>>,
    /// 子源 client_id 的配置列表序快照:merge_cache 按此顺序去重,
    /// 保证与 [`get_instances`](crate::composite::CompositeDiscoveryClient::get_instances) 的
    /// 「配置列表序首现胜出」完全一致。
    pub(crate) order: Mutex<Vec<String>>,
    /// 子源订阅句柄列表:(client_id, 句柄)。unsubscribe 时按句柄精确注销
    /// 各子源回调,不碰并发新订阅注册的回调。
    pub(crate) child_tokens: Mutex<Vec<(String, SubscriptionToken)>>,
    /// 合并回调(LB 实例刷新)
    pub(crate) callback: DiscoveryCallback,
    /// 订阅是否已退役/取消。当订阅被替换或退订时置真，通知后台重试任务立即终止
    pub(crate) cancelled: Arc<AtomicBool>,
}

impl ServiceSubscription {
    /// 合并所有子源实例快照并去重（仅克隆 `Arc<ServiceInstance>` 引用计数，零深拷贝）。
    ///
    /// 按配置列表序遍历(与 get_instances 一致):多源提供相同 instance_id 时,
    /// 配置列表中靠前的源胜出。
    pub(crate) fn merge_cache(&self) -> InstanceSnapshot {
        let guard = self.cache.lock();
        let order = self.order.lock();
        let mut merged_instances: Vec<Arc<ServiceInstance>> = Vec::new();
        let mut merged_seen_ids: HashSet<&str> = HashSet::new();
        for id in order.iter() {
            if let Some(list) = guard.get(id) {
                for inst in list.iter() {
                    if merged_seen_ids.insert(inst.instance_id.as_str()) {
                        merged_instances.push(inst.clone());
                    }
                }
            }
        }
        merged_instances.into()
    }
}
