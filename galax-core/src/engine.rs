use std::collections::HashMap;
use std::sync::Arc;
use galax_discovery::LoadBalancerRegistry;
use galax_plugin::{create_plugin, GatewayPlugin};
use arc_swap::ArcSwap;
use galax_router::{RouteRegistry, PluginDefinition};

pub struct Gateway {
    /// 路由匹配注册表（采用 ArcSwap 无锁支持热更新）
    pub route_registry: ArcSwap<RouteRegistry>,
    /// 负载均衡器注册表（管理所有微服务的懒加载 LB）
    pub lb_registry: Arc<LoadBalancerRegistry>,
    /// 预解析并合并好的插件链条，键为路由 ID，值为合并后的插件列表（全局 + 局域，采用 ArcSwap 支持热更新）
    pub plugin_cache: ArcSwap<HashMap<String, Vec<Arc<dyn GatewayPlugin>>>>,
}

/// 针对给定的路由表和全局插件列表，构建对应的插件缓存，并在此阶段执行基于 order 优先级的预合并排序。
pub fn build_plugin_cache(
    route_registry: &RouteRegistry,
    global_plugins: &[PluginDefinition],
) -> HashMap<String, Vec<Arc<dyn GatewayPlugin>>> {
    // 1. 预先解析全局插件及其优先级
    let mut global_list = Vec::new();
    for def in global_plugins {
        if let Some(plugin) = create_plugin(def) {
            global_list.push((plugin, def.order));
        }
    }

    let mut plugin_map = HashMap::new();
    
    // 2. 遍历路由并进行混合稳定排序
    for (route_id, route) in route_registry.get_routes() {
        let mut merged_list = global_list.clone(); // 拷贝 Arc 指针和对应的 order
        
        for def in &route.plugins {
            if let Some(plugin) = create_plugin(def) {
                merged_list.push((plugin, def.order));
            }
        }
        
        // 按照 order 优先级从小到大稳定排序，order 越小越先执行
        merged_list.sort_by_key(|item| item.1);
        
        // 提取最终有序的插件特征对象列表
        let route_chain: Vec<Arc<dyn GatewayPlugin>> = merged_list.into_iter().map(|item| item.0).collect();
        plugin_map.insert(route_id.clone(), route_chain);
    }
    plugin_map
}

impl Gateway {
    /// 创建一个新的网关引擎实例。
    pub fn new(
        route_registry: RouteRegistry,
        lb_registry: Arc<LoadBalancerRegistry>,
        plugin_cache: HashMap<String, Vec<Arc<dyn GatewayPlugin>>>,
    ) -> Self {
        Self {
            route_registry: ArcSwap::new(Arc::new(route_registry)),
            lb_registry,
            plugin_cache: ArcSwap::new(Arc::new(plugin_cache)),
        }
    }
}

impl Clone for Gateway {
    fn clone(&self) -> Self {
        Self {
            route_registry: ArcSwap::new(self.route_registry.load_full()),
            lb_registry: self.lb_registry.clone(),
            plugin_cache: ArcSwap::new(self.plugin_cache.load_full()),
        }
    }
}
