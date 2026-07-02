use std::collections::HashMap;
use std::sync::Arc;
use galax_lb::LoadBalancerRegistry;
use galax_plugin::{create_plugin, GatewayPlugin};
use arc_swap::ArcSwap;
use galax_router::{RouteRegistry, PluginDefinition};

/// 网关运行期核心状态，保证路由树与插件执行链更新的绝对原子一致性
pub struct GatewayState {
    pub route_registry: Arc<RouteRegistry>,
    pub plugin_cache: Arc<HashMap<String, Vec<Arc<dyn GatewayPlugin>>>>,
}

pub struct Gateway {
    /// 包含路由匹配与插件缓存的原子状态实体
    pub state: ArcSwap<GatewayState>,
    /// 负载均衡器注册表（管理所有微服务的懒加载 LB）
    pub lb_registry: Arc<LoadBalancerRegistry>,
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
            state: ArcSwap::new(Arc::new(GatewayState {
                route_registry: Arc::new(route_registry),
                plugin_cache: Arc::new(plugin_cache),
            })),
            lb_registry,
        }
    }
}

impl Clone for Gateway {
    fn clone(&self) -> Self {
        Self {
            state: ArcSwap::new(self.state.load_full()),
            lb_registry: self.lb_registry.clone(),
        }
    }
}
