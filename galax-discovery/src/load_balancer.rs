use arc_swap::ArcSwap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use crate::instance::ServiceInstance;

/// 单个服务的负载均衡器。内部包含实例列表的原子缓存以及 Watcher 订阅协程。
pub struct ServiceLoadBalancer {
    service_name: String,
    instances: ArcSwap<Vec<ServiceInstance>>,
    index: AtomicUsize,
}

impl ServiceLoadBalancer {
    /// 构造方法。接收当前已拉取到的第一批物理实例。
    pub fn new(service_name: String, initial_instances: Vec<ServiceInstance>) -> Self {
        Self {
            service_name,
            instances: ArcSwap::new(Arc::new(initial_instances)),
            index: AtomicUsize::new(0),
        }
    }

    /// 获取并递增负载均衡轮询序号。
    pub fn next_index(&self) -> usize {
        use std::sync::atomic::Ordering;
        self.index.fetch_add(1, Ordering::Relaxed)
    }

    /// 轮询挑选一个服务实例。支持通过 tag 进行过滤。
    pub fn choose_instance(&self, tag_filter: Option<&str>) -> Option<ServiceInstance> {
        let all_insts = self.instances.load();
        
        // 过滤出符合标签的实例
        let filtered: Vec<&ServiceInstance> = if let Some(tag) = tag_filter {
            all_insts.iter().filter(|inst| inst.tags.contains(&tag.to_string())).collect()
        } else {
            all_insts.iter().collect()
        };

        if filtered.is_empty() {
            log::warn!("服务 {} 找不到可用实例 (Tag: {:?})", self.service_name, tag_filter);
            return None;
        }

        // 简单的 Round-Robin 算法
        let current_index = self.index.fetch_add(1, Ordering::Relaxed);
        let selected = filtered[current_index % filtered.len()];
        Some((*selected).clone())
    }

    /// 获取当前负载均衡器缓存的所有可用实例列表。
    pub fn get_all_instances(&self) -> Vec<ServiceInstance> {
        (**self.instances.load()).clone()
    }

    /// 更新实例缓存列表。
    pub fn update_instances(&self, new_instances: Vec<ServiceInstance>) {
        log::info!("服务 {} 的实例列表已刷新，数量: {}", self.service_name, new_instances.len());
        self.instances.store(Arc::new(new_instances));
    }
}
