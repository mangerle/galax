use std::collections::HashMap;
use std::sync::Arc;
use galax_discovery::LoadBalancerRegistry;
use galax_filter::{create_filter, GatewayFilter};
use arc_swap::ArcSwap;
use galax_router::{RouteRegistry, FilterDefinition};

pub struct Gateway {
    /// 路由匹配注册表（采用 ArcSwap 无锁支持热更新）
    pub route_registry: ArcSwap<RouteRegistry>,
    /// 负载均衡器注册表（管理所有微服务的懒加载 LB）
    pub lb_registry: Arc<LoadBalancerRegistry>,
    /// 预解析并合并好的过滤器链条，键为路由 ID，值为合并后的过滤器列表（全局 + 局域，采用 ArcSwap 支持热更新）
    pub filter_cache: ArcSwap<HashMap<String, Vec<Arc<dyn GatewayFilter>>>>,
}

/// 针对给定的路由表和全局过滤器列表，构建对应的过滤器缓存，并在此阶段执行基于 order 优先级的预合并排序。
pub fn build_filter_cache(
    route_registry: &RouteRegistry,
    global_filters: &[FilterDefinition],
) -> HashMap<String, Vec<Arc<dyn GatewayFilter>>> {
    // 1. 预先解析全局过滤器及其优先级
    let mut global_list = Vec::new();
    for def in global_filters {
        if let Some(filter) = create_filter(def) {
            global_list.push((filter, def.order));
        }
    }

    let mut filter_map = HashMap::new();
    
    // 2. 遍历路由并进行混合稳定排序
    for (route_id, route) in route_registry.get_routes() {
        let mut merged_list = global_list.clone(); // 拷贝 Arc 指针和对应的 order
        
        for def in &route.filters {
            if let Some(filter) = create_filter(def) {
                merged_list.push((filter, def.order));
            }
        }
        
        // 按照 order 优先级从小到大稳定排序，order 越小越先执行
        merged_list.sort_by_key(|item| item.1);
        
        // 提取最终有序的过滤器特征对象列表
        let route_chain: Vec<Arc<dyn GatewayFilter>> = merged_list.into_iter().map(|item| item.0).collect();
        filter_map.insert(route_id.clone(), route_chain);
    }
    filter_map
}

impl Gateway {
    /// 创建一个新的网关引擎实例。
    pub fn new(
        route_registry: RouteRegistry,
        lb_registry: Arc<LoadBalancerRegistry>,
        filter_cache: HashMap<String, Vec<Arc<dyn GatewayFilter>>>,
    ) -> Self {
        Self {
            route_registry: ArcSwap::new(Arc::new(route_registry)),
            lb_registry,
            filter_cache: ArcSwap::new(Arc::new(filter_cache)),
        }
    }
}

impl Clone for Gateway {
    fn clone(&self) -> Self {
        Self {
            route_registry: ArcSwap::new(self.route_registry.load_full()),
            lb_registry: self.lb_registry.clone(),
            filter_cache: ArcSwap::new(self.filter_cache.load_full()),
        }
    }
}
