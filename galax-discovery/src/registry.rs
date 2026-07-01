use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex as TokioMutex, OnceCell};
use crate::client::DiscoveryClient;
use crate::load_balancer::ServiceLoadBalancer;

/// 负载均衡器注册表，负责管理所有微服务的 ServiceLoadBalancer 实例。
/// 支持懒加载和基于 OnceCell 的并发 SingleFlight 保护。
pub struct LoadBalancerRegistry {
    discovery_client: Arc<dyn DiscoveryClient>,
    /// 为每个服务名分配一个 OnceCell，用来做懒加载初始化
    cells: TokioMutex<HashMap<String, Arc<OnceCell<Arc<ServiceLoadBalancer>>>>>,
}

impl LoadBalancerRegistry {
    pub fn new(discovery_client: Arc<dyn DiscoveryClient>) -> Self {
        Self {
            discovery_client,
            cells: TokioMutex::new(HashMap::new()),
        }
    }

    /// 获取或懒加载创建指定微服务的负载均衡器。
    /// 高并发下，针对同一个服务名，该函数只会触发一次网络调用 and 一次 Watcher 协程的启动。
    pub async fn get_or_create_load_balancer(&self, service_name: &str) -> Result<Arc<ServiceLoadBalancer>> {
        let mut lock = self.cells.lock().await;
        
        // 获取或初始化该服务的 OnceCell
        let cell = lock
            .entry(service_name.to_string())
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone();
            
        drop(lock); // 尽快释放锁以允许其他服务并发初始化

        // 在 OnceCell 内部安全地进行异步初始化（SingleFlight 拦截）
        let lb = cell
            .get_or_init(|| async {
                log::info!("首笔请求命中了服务 [{}] 的路由，启动懒加载初始化过程...", service_name);
                
                // 1. 物理拉取：从注册中心获取第一批实例
                let initial_instances = match self.discovery_client.get_instances(service_name).await {
                    Ok(list) => list,
                    Err(e) => {
                        log::error!("首次拉取服务 [{}] 实例失败: {:?}", service_name, e);
                        vec![]
                    }
                };

                let lb = Arc::new(ServiceLoadBalancer::new(service_name.to_string(), initial_instances));

                // 2. 纯 Push 驱动事件监听（消除 5 秒轮询）
                let client_clone = self.discovery_client.clone();
                let lb_clone = lb.clone();
                let svc_name_str = service_name.to_string();

                let callback = Arc::new(move |new_instances| {
                    log::info!("接收到服务 [{}] 的实例变更推送事件，正在刷新本地负载均衡器...", svc_name_str);
                    lb_clone.update_instances(new_instances);
                });

                if let Err(e) = client_clone.subscribe(service_name, callback).await {
                    log::error!("为服务 [{}] 注册变更推送订阅失败: {:?}", service_name, e);
                } else {
                    log::info!("为服务 [{}] 成功注册 Nacos Push 事件监听器", service_name);
                }

                lb
            })
            .await;

        Ok(lb.clone())
    }
}
