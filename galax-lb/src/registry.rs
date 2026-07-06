use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use arc_swap::ArcSwap;
use tokio::sync::{Mutex as TokioMutex, OnceCell};

use galax_discovery::DiscoveryClient;

use crate::load_balancer::{LbPolicy, ServiceLoadBalancer};

/// 负载均衡器注册表，负责管理所有微服务的 [`ServiceLoadBalancer`] 实例。
///
/// - 首次访问某个服务时通过 [`OnceCell`] 做 SingleFlight 懒加载；
/// - 服务级 LB 策略保存在 [`ArcSwap`] 中，可通过 [`apply_policies`](Self::apply_policies)
///   在运行时热切换；策略变更会驱逐对应服务的旧 LB 实例，使新策略即时生效。
pub struct LoadBalancerRegistry {
    /// 服务发现客户端,启动时由后台 Service 注入(OnceCell 延迟)。
    /// 延迟注入是为了让 Nacos 等依赖 Runtime 的客户端能在 Pingora Runtime 内构造,
    /// 避免在临时 Runtime 构造后因 Runtime 销毁导致长连接断开。
    discovery_client: OnceCell<Arc<dyn DiscoveryClient>>,
    /// 服务名 → 负载均衡策略名 的映射。使用 [`ArcSwap`] 使得热路径读取无锁,
    /// [`apply_policies`](Self::apply_policies) 通过整体替换完成原子更新。
    service_policies: ArcSwap<HashMap<String, String>>,
    /// 已初始化 LB 的无锁读缓存(热路径命中即返回,绕过 [`cells`] 锁)。
    /// A/B 优化:原实现每请求都走 `cells.lock()`,全局 TokioMutex 串行化限制 QPS。
    lb_cache: ArcSwap<HashMap<String, Arc<ServiceLoadBalancer>>>,
    /// 为每个服务名分配一个 [`OnceCell`],用来做懒加载初始化(仅冷路径:首次访问/驱逐后)
    cells: TokioMutex<HashMap<String, Arc<OnceCell<Arc<ServiceLoadBalancer>>>>>,
}

impl LoadBalancerRegistry {
    pub fn new(service_policies: HashMap<String, String>) -> Self {
        Self {
            discovery_client: OnceCell::new(),
            service_policies: ArcSwap::new(Arc::new(service_policies)),
            lb_cache: ArcSwap::new(Arc::new(HashMap::new())),
            cells: TokioMutex::new(HashMap::new()),
        }
    }

    /// 注入服务发现客户端。由 `DynamicRouteDiscoveryService` 在 Pingora Runtime
    /// 内构造客户端后调用一次。重复注入会被忽略并告警。
    pub fn set_discovery_client(&self, client: Arc<dyn DiscoveryClient>) {
        if self.discovery_client.set(client).is_err() {
            log::warn!("discovery_client 已注入,重复注入被忽略");
        }
    }

    /// 获取或懒加载创建指定微服务的负载均衡器。
    pub async fn get_or_create_load_balancer(
        &self,
        service_name: &str,
    ) -> Result<Arc<ServiceLoadBalancer>> {
        // A/B 优化:热路径先走无锁读缓存,命中即返回,绕过 cells 锁的串行化。
        // 原实现每请求都 cells.lock().await,全局 TokioMutex 限制了 QPS(~42k 天花板)。
        if let Some(lb) = self.lb_cache.load().get(service_name) {
            return Ok(lb.clone());
        }

        // discovery_client 由后台 Service 在启动时注入;未注入时(空配置窗口期)快速失败。
        // 空配置窗口期无路由匹配,请求在 request_filter 阶段 404,不会进入此处。
        let discovery_client = self
            .discovery_client
            .get()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "discovery_client 尚未注入,无法懒加载服务 [{}] 的负载均衡器",
                    service_name
                )
            })?
            .clone();

        let mut lock = self.cells.lock().await;

        let cell = lock
            .entry(service_name.to_string())
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone();

        drop(lock); // 尽快释放锁

        let lb = cell
            .get_or_init(|| async {
                log::info!(
                    "首笔请求命中了服务 [{}] 的路由，启动懒加载初始化过程...",
                    service_name
                );

                // 1. 物理拉取：从注册中心获取第一批实例
                let initial_instances = match discovery_client.get_instances(service_name).await {
                    Ok(list) => list,
                    Err(e) => {
                        log::error!("首次拉取服务 [{}] 实例失败: {:?}", service_name, e);
                        vec![]
                    }
                };

                // 读取当前生效的策略快照,unknown 服务回落到 round_robin
                let policies = self.service_policies.load();
                let policy_str = policies
                    .get(service_name)
                    .map(|s| s.as_str())
                    .unwrap_or("round_robin");
                let policy = match LbPolicy::from_policy_name(policy_str) {
                    Some(p) => p,
                    None => {
                        // 拼错的策略名不静默生效:告警并回落 round_robin,
                        // 让运维在首笔请求时即可从日志发现配置错误
                        log::warn!(
                            "服务 [{}] 配置了未知的负载均衡策略 {:?},回落到 round_robin",
                            service_name,
                            policy_str
                        );
                        LbPolicy::RoundRobin
                    }
                };

                let lb = Arc::new(ServiceLoadBalancer::new(
                    service_name.to_string(),
                    initial_instances,
                    policy,
                ));

                // 2. 注册变更监听
                let client_clone = discovery_client.clone();
                let lb_clone = lb.clone();
                let svc_name_str = service_name.to_string();

                let callback = Arc::new(move |new_instances| {
                    log::info!(
                        "接收到服务 [{}] 的实例变更推送事件，正在刷新本地负载均衡器...",
                        svc_name_str
                    );
                    lb_clone.update_instances(new_instances);
                });

                if let Err(e) = client_clone.subscribe(service_name, callback).await {
                    log::error!("为服务 [{}] 注册变更推送订阅失败: {:?}", service_name, e);
                } else {
                    log::info!("为服务 [{}] 成功注册事件监听器", service_name);
                }

                lb
            })
            .await;

        let lb = lb.clone();
        // 冷路径:初始化成功后写入无锁读缓存,后续请求命中缓存绕过 cells 锁
        self.lb_cache.rcu(|cache| {
            let mut new = (**cache).clone();
            new.insert(service_name.to_string(), lb.clone());
            Arc::new(new)
        });
        Ok(lb)
    }

    /// 热切换服务级 LB 策略配置。
    ///
    /// 与旧策略逐项比对，对以下情况驱逐已缓存的 [`ServiceLoadBalancer`] 实例，
    /// 使其在下次请求时以新策略重新懒加载，从而做到「策略修改即时生效」：
    ///
    /// - 服务仍在,但 `lb_policy` 与旧值不一致；
    /// - 服务被从新配置移除(此时回落默认策略,行为可能变化,统一驱逐更安全)；
    /// - 服务在新配置里新增,但此前已按默认策略懒加载过(需驱逐以套用显式策略)。
    ///
    /// 注意:驱逐仅清除注册表中的 [`OnceCell`] 记录,已在处理中的连接不受影响;
    /// 变化影响新连接的挑选行为,与设计文档中「即时生效」的语义一致。
    ///
    /// 实现细节:必须 **先驱逐 cells,再 store 新策略**(在同一个 cells 锁内)。
    /// 若反过来,中间会有 "新策略对热路径可见但旧 LB 仍存活" 的窗口,
    /// 导致新请求命中旧 LB 实例而非新策略,违反即时生效语义。
    pub async fn apply_policies(&self, new_policies: HashMap<String, String>) {
        let old = self.service_policies.load_full();

        // 汇总所有需要驱逐的服务名(去重)
        let mut to_evict: HashSet<String> = HashSet::new();

        // 1. 老配置里策略变化 / 被删除的服务
        for (svc, old_policy) in old.iter() {
            match new_policies.get(svc) {
                Some(new_policy) if new_policy == old_policy => {}
                _ => {
                    to_evict.insert(svc.clone());
                }
            }
        }

        // 2. 新配置里新出现的服务:若此前已以默认策略懒加载,需要驱逐以启用新策略
        for svc in new_policies.keys() {
            if !old.contains_key(svc) {
                to_evict.insert(svc.clone());
            }
        }

        // 关键顺序:必须在 cells 锁内**先驱逐旧 LB,再 store 新策略**。
        // 若反过来,中间会出现"新策略对热路径可见但旧 LB 仍存活"的窗口,
        // 导致新请求命中旧 LB 实例而非新策略,违反即时生效语义。
        let mut cells = self.cells.lock().await;
        let mut evicted = 0usize;
        for svc in &to_evict {
            if cells.remove(svc).is_some() {
                evicted += 1;
                log::info!(
                    "LB 策略变更:驱逐服务 [{}] 的负载均衡器,下次请求将以新策略重建",
                    svc
                );
            }
        }
        // 同步清无锁读缓存中被驱逐的服务,使新请求走冷路径以新策略重建
        if evicted > 0 {
            self.lb_cache.rcu(|cache| {
                let mut new = (**cache).clone();
                for svc in &to_evict {
                    new.remove(svc);
                }
                Arc::new(new)
            });
        }
        // 在 cells 锁内完成策略替换:新策略与"无旧 LB"对外同时可见
        self.service_policies.store(Arc::new(new_policies));

        if to_evict.is_empty() {
            log::debug!("负载均衡策略无实质变化,跳过驱逐");
        } else {
            log::info!(
                "负载均衡策略热更新完成,共评估 {} 个服务,实际驱逐已存在实例 {} 个",
                to_evict.len(),
                evicted
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap as StdHashMap;

    /// 构造一个空服务的最小 StaticDiscoveryClient,用于测试 apply_policies 顺序
    fn empty_discovery() -> Arc<dyn DiscoveryClient> {
        Arc::new(galax_discovery::StaticDiscoveryClient::new(
            StdHashMap::new(),
        ))
    }

    #[tokio::test]
    async fn test_apply_policies_changed_strategy_evicts_old_lb() {
        // 场景:服务 X 显式注册 round_robin,触发懒加载后
        // 调用 apply_policies(X=random),验证旧 LB 被驱逐。
        // 不验证新 LB 的具体策略(那需要窥探内部状态,违反"不为测试而新增"原则),
        // 仅通过 Arc::ptr_eq 证明驱逐发生。
        let mut init_p = StdHashMap::new();
        init_p.insert("X".to_string(), "round_robin".to_string());
        let reg = LoadBalancerRegistry::new(init_p);
        reg.set_discovery_client(empty_discovery());

        let lb1 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("create ok");

        let mut new_p = StdHashMap::new();
        new_p.insert("X".to_string(), "random".to_string());
        reg.apply_policies(new_p).await;

        let lb2 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("recreate ok");
        assert!(
            !Arc::ptr_eq(&lb1, &lb2),
            "应用新策略后必须驱逐旧 LB,新旧 Arc 指针必须不同"
        );
    }

    #[tokio::test]
    async fn test_apply_policies_unchanged_strategy_does_not_evict() {
        // 场景:服务 Y 显式注册 round_robin,懒加载后再 apply 同策略 → 不应驱逐
        // 避免无谓的连接抖动
        let mut init_p = StdHashMap::new();
        init_p.insert("Y".to_string(), "round_robin".to_string());
        let reg = LoadBalancerRegistry::new(init_p);
        reg.set_discovery_client(empty_discovery());
        let lb1 = reg
            .get_or_create_load_balancer("Y")
            .await
            .expect("create ok");

        let mut same = StdHashMap::new();
        same.insert("Y".to_string(), "round_robin".to_string());
        reg.apply_policies(same).await;

        let lb2 = reg
            .get_or_create_load_balancer("Y")
            .await
            .expect("recreate ok");
        assert!(
            Arc::ptr_eq(&lb1, &lb2),
            "策略未变时不应驱逐,新拿到的 Arc 应与原 LB 同源"
        );
    }

    #[tokio::test]
    async fn test_apply_policies_removed_service_evicts() {
        // 场景:服务 X 显式注册到策略表,apply_policies 传不含 X 的 map →
        // X 走默认策略,实现上选择"统一驱逐"以防策略含义变化,验证 X 被驱逐
        let mut init_p = StdHashMap::new();
        init_p.insert("X".to_string(), "round_robin".to_string());
        let reg = LoadBalancerRegistry::new(init_p);
        reg.set_discovery_client(empty_discovery());
        let lb1 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("create ok");

        reg.apply_policies(StdHashMap::new()).await;

        let lb2 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("recreate ok");
        assert!(!Arc::ptr_eq(&lb1, &lb2), "服务从策略表移除后必须驱逐旧 LB");
    }

    #[tokio::test]
    async fn test_apply_policies_new_service_evicts_previous_default() {
        // 场景:服务 X 此前以默认策略懒加载,之后用户在策略里显式配置 X=random。
        // 验证旧默认策略 LB 被驱逐。仅验证 Arc 指针不同,不窥探新 LB 的具体策略。
        let reg = LoadBalancerRegistry::new(StdHashMap::new());
        reg.set_discovery_client(empty_discovery());
        let lb1 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("create ok");

        let mut new_p = StdHashMap::new();
        new_p.insert("X".to_string(), "random".to_string());
        reg.apply_policies(new_p).await;

        let lb2 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("recreate ok");
        assert!(
            !Arc::ptr_eq(&lb1, &lb2),
            "新增显式策略必须驱逐已按默认策略懒加载的旧 LB"
        );
    }
}
