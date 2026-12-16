use std::sync::Arc;

use super::RouteEntry;

/// 挂载在 Radix Tree 节点的候选路由链（使用紧凑不可变切片共享，消除重复 Vec 克隆）。
#[derive(Debug)]
pub(crate) struct RouteChain<T = ()> {
    /// 候选路由条目切片，按 Order 升序 (数值越小越优先) 排序
    pub(crate) routes: Arc<[Arc<RouteEntry<T>>]>,
}

impl<T> Clone for RouteChain<T> {
    fn clone(&self) -> Self {
        Self {
            routes: self.routes.clone(),
        }
    }
}
