use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use futures::FutureExt;
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;

use galax_common::{HealthCheckConfig, LbPolicy};
use galax_discovery::DiscoveryClient;

use crate::service_lb::ServiceLoadBalancer;

/// 单服务的懒加载 cell:OnceCell 内保存 `Result<LB + watch 转发任务句柄>`,
/// 构建失败时调用方移除 cell 使下次请求重试。
type LoadBalancerCell = Arc<OnceCell<Result<(Arc<ServiceLoadBalancer>, JoinHandle<()>)>>>;

/// 跨轮次健康检查全局最大并发探测服务数。
const MAX_CONCURRENT_HEALTH_CHECKS: usize = 32;

/// 负载均衡器注册表，负责管理所有微服务的 [`ServiceLoadBalancer`] 实例。
///
/// - 首次访问某个服务时通过 [`OnceCell`] 做 SingleFlight 懒加载；
/// - 服务级 LB 策略保存在 [`ArcSwap`] 中，可通过 [`apply_policies`](Self::apply_policies)
///   在运行时热切换；策略变更会驱逐对应服务的旧 LB 实例，使新策略即时生效。
pub struct LoadBalancerRegistry {
    /// 服务发现客户端抽象,启动时由控制面注入(OnceCell 延迟)。
    discovery_client: OnceCell<Arc<dyn DiscoveryClient>>,
    /// 服务名 → 负载均衡策略 的映射。使用 [`ArcSwap`] 使得热路径读取无锁,
    /// [`apply_policies`](Self::apply_policies) 通过整体替换完成原子更新。
    service_policies: ArcSwap<HashMap<String, LbPolicy>>,
    /// 服务名 → 健康检查配置 的映射, 用于懒加载时构建健康检查器。
    /// 为 `None` 表示该服务不启用健康检查。
    health_check_configs: ArcSwap<HashMap<String, Option<HealthCheckConfig>>>,
    /// 服务名 → [`OnceCell`]<LB> 的并发映射,单字段同时承担「热路径读」与「懒加载初始化」职责。
    cells: DashMap<String, LoadBalancerCell>,
    /// 已就绪服务的无锁只读快照缓存（供数据面 O(1) 纯无锁查找，免去 DashMap 分片锁竞争）。
    ready_cache: ArcSwap<HashMap<String, Arc<ServiceLoadBalancer>>>,
    /// 跨轮次全局健康检查并发控制信号量（防止慢服务跨 tick 叠加突破并发上限）
    health_check_semaphore: Arc<tokio::sync::Semaphore>,
    /// 纳管全部健康检查探测任务的 JoinSet，Drop 时统一 abort，避免孤儿任务泄漏
    health_check_tasks: parking_lot::Mutex<tokio::task::JoinSet<()>>,
}

impl Drop for LoadBalancerRegistry {
    fn drop(&mut self) {
        self.health_check_tasks.lock().abort_all();
        for entry in self.cells.iter() {
            if let Some(Ok((_, handle))) = entry.value().get() {
                handle.abort();
            }
        }
    }
}

impl Default for LoadBalancerRegistry {
    /// 空策略注册表:无初始服务策略、无服务发现客户端(后者由后台 Service 延迟注入)。
    fn default() -> Self {
        Self::new(HashMap::new())
    }
}

impl LoadBalancerRegistry {
    pub fn new(service_policies: HashMap<String, LbPolicy>) -> Self {
        Self {
            discovery_client: OnceCell::new(),
            service_policies: ArcSwap::new(Arc::new(service_policies)),
            health_check_configs: ArcSwap::new(Arc::new(HashMap::new())),
            cells: DashMap::new(),
            ready_cache: ArcSwap::new(Arc::new(HashMap::new())),
            health_check_semaphore: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_HEALTH_CHECKS,
            )),
            health_check_tasks: parking_lot::Mutex::new(tokio::task::JoinSet::new()),
        }
    }

    /// 热路径无锁查找已就绪的服务级负载均衡器（直接读取 `ready_cache`）。
    #[inline]
    pub fn get_ready(&self, service_name: &str) -> Option<Arc<ServiceLoadBalancer>> {
        self.ready_cache.load().get(service_name).cloned()
    }

    /// 刷新 `ready_cache` 无锁快照（在构建、GC 回收等冷路径调用）。
    fn refresh_ready_cache(&self) {
        self.ready_cache.store(Arc::new(self.active_balancers()));
    }

    /// 注入服务发现客户端抽象。重复注入会被忽略并告警。
    pub fn set_discovery_client(&self, client: Arc<dyn DiscoveryClient>) {
        if self.discovery_client.set(client).is_err() {
            log::warn!("服务发现客户端已注入，重复注入请求已被忽略");
        }
    }

    /// 获取已注入的服务发现客户端抽象(尚未注入时返回 None)。
    pub fn discovery_client(&self) -> Option<&Arc<dyn DiscoveryClient>> {
        self.discovery_client.get()
    }

    /// 获取已加载的所有服务的负载均衡器快照，供控制台等查询运行时状态。
    pub fn active_balancers(&self) -> HashMap<String, Arc<ServiceLoadBalancer>> {
        let mut map = HashMap::new();
        for entry in self.cells.iter() {
            if let Some(Ok((lb, _))) = entry.value().get() {
                map.insert(entry.key().clone(), lb.clone());
            }
        }
        map
    }

    /// 获取或懒加载创建指定微服务的负载均衡器。
    pub async fn get_or_create_load_balancer(
        &self,
        service_name: &str,
    ) -> Result<Arc<ServiceLoadBalancer>> {
        // 热路径:DashMap 分片读 + OnceCell::get 无锁读,命中即返回。
        // Ref 在 and_then 闭包内完成 get+clone 即 drop,不跨 await 持有分片读锁。
        if let Some(lb) = self.cells.get(service_name).and_then(|entry| {
            entry
                .get()
                .and_then(|r| r.as_ref().ok().map(|(lb, _)| lb.clone()))
        }) {
            return Ok(lb);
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

        // 冷路径:取出(或首次创建)该服务的 OnceCell。
        // 关键:只 clone 出 Arc<OnceCell> 后立即 drop Entry 写锁,避免跨 await 持有分片写锁。
        let cell = self
            .cells
            .entry(service_name.to_string())
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone();

        // OnceCell::get_or_init 提供 SingleFlight:并发首次访问只执行一次初始化闭包,
        // 其余请求等待并共享结果;同时覆盖「cell 已存在但尚未初始化」的中间态。
        let result = cell
            .get_or_init(|| async {
                self.build_load_balancer(service_name, discovery_client.clone(), &cell)
                    .await
            })
            .await;
        match result {
            Ok((lb, _)) => {
                self.refresh_ready_cache();
                Ok(lb.clone())
            }
            Err(e) => {
                // 构建失败(首次拉取/订阅失败,无实例变更推送通道):移除 cell,
                // 下次请求重新走懒加载直到成功,修复「失败后永久 503」问题。
                // 移除前校验 Arc 指针身份:构建期间其他请求可能已重建出新 cell
                // (如驱逐后并发懒加载),无条件 remove 会误删新 cell、使并发
                // 构建成果丢失并退化回重复失败。
                let is_current = self
                    .cells
                    .get(service_name)
                    .map(|entry| Arc::ptr_eq(entry.value(), &cell))
                    .unwrap_or(false);
                if is_current {
                    self.cells.remove(service_name);
                }
                Err(anyhow::anyhow!(
                    "服务 [{service_name}] 负载均衡器懒加载失败: {e}"
                ))
            }
        }
    }

    /// 构建并初始化单个服务的负载均衡器,通过 `watch_service` 监听实例变更。
    /// 由 [`OnceCell::get_or_init`] 保证对同一服务全局只执行一次。
    async fn build_load_balancer(
        &self,
        service_name: &str,
        discovery_client: Arc<dyn DiscoveryClient>,
        cell: &LoadBalancerCell,
    ) -> Result<(Arc<ServiceLoadBalancer>, JoinHandle<()>)> {
        log::info!(
            "首笔请求命中了服务 [{}] 的路由，启动懒加载初始化过程...",
            service_name
        );

        // 1. 物理拉取：从注册中心获取第一批实例
        let initial_instances = match discovery_client.get_instances(service_name).await {
            Ok(list) => list,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "首次拉取服务 [{service_name}] 实例失败: {e}"
                ));
            }
        };

        let policies = self.service_policies.load();
        let policy = policies
            .get(service_name)
            .copied()
            .unwrap_or(LbPolicy::RoundRobin);

        let hc_configs = self.health_check_configs.load();
        let hc_cfg = hc_configs.get(service_name).and_then(|c| c.as_ref());

        let lb = Arc::new(ServiceLoadBalancer::new(
            service_name.to_string(),
            initial_instances,
            policy,
            hc_cfg,
        ));

        // 2. 注册 watch 变更监听
        let mut rx = match discovery_client.watch_service(service_name).await {
            Ok(rx) => rx,
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "为服务 [{service_name}] 建立实例变更 watch 失败: {e}"
                ));
            }
        };
        log::info!(
            "已成功为服务 [service={}] 建立实例变更 watch 监听",
            service_name
        );

        let is_orphan = self
            .cells
            .get(service_name)
            .map(|entry| !Arc::ptr_eq(entry.value(), cell))
            .unwrap_or(true);
        if is_orphan {
            log::warn!(
                "服务 [{}] 在初始化期间已被策略驱逐,放弃本次构建",
                service_name
            );
            return Err(anyhow::anyhow!(
                "服务 [{service_name}] 在初始化期间已被策略驱逐"
            ));
        }

        rx.borrow_and_update();
        let lb_clone = lb.clone();
        let svc_name_str = service_name.to_string();
        let handle = tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let new_instances = rx.borrow().clone();
                log::info!(
                    "接收到服务 [service={}] 的实例变更推送事件，正在刷新本地负载均衡器...",
                    svc_name_str
                );
                lb_clone.update_instances_snapshot(&new_instances);
            }
            log::debug!("服务 [{}] 实例变更 watch 监听任务已退出", svc_name_str);
        });

        Ok((lb, handle))
    }

    /// 更新服务级的健康检查配置。
    /// 已存在的 LB 实例通过 [`ServiceLoadBalancer::reconfigure_health_check`] 原位热更新，
    /// 不驱逐 LB、不丢失轮询位置与连接计数等内部状态。
    /// 尚未懒加载的服务仅更新配置快照，新 LB 构造时自动读取。
    pub async fn apply_health_check_configs(
        &self,
        configs: HashMap<String, Option<HealthCheckConfig>>,
    ) {
        let old = self.health_check_configs.load_full();

        // 先 store 新配置，保证后续懒加载读取最新值
        self.health_check_configs.store(Arc::new(configs));

        // store 后配置稳定，循环外 load 一次复用，避免每轮重复 load
        let new_configs = self.health_check_configs.load();

        // 遍历所有已懒加载的 cells，对变更的服务原位更新健康检查器
        let mut updated = 0usize;
        for entry in self.cells.iter() {
            let svc = entry.key();
            if let Some(Ok((lb, _))) = entry.value().get() {
                let old_cfg = old.get(svc).and_then(|c| c.as_ref());
                let new_cfg = new_configs.get(svc).and_then(|c| c.as_ref()).cloned();

                // 浅比较：None vs Some 或 字段值变化 均触发原位更新
                if old_cfg != new_cfg.as_ref() {
                    lb.reconfigure_health_check(new_cfg.as_ref());
                    updated += 1;
                }
            }
        }

        if updated > 0 {
            log::info!(
                "健康检查配置热更新完成，共原位更新 {} 个已懒加载的服务",
                updated
            );
        }
    }

    /// 回收已下线服务（不在 `active_services` 中）的负载均衡器与 watch 转发任务。
    pub fn gc_unused(&self, active_services: &HashSet<String>) -> usize {
        let stale_keys: Vec<String> = self
            .cells
            .iter()
            .filter(|entry| !active_services.contains(entry.key()))
            .map(|entry| entry.key().clone())
            .collect();
        if stale_keys.is_empty() {
            return 0;
        }
        let mut removed = 0usize;
        for key in stale_keys {
            if !active_services.contains(&key)
                && let Some((_, cell)) = self.cells.remove(&key)
            {
                if let Some(Ok((_, handle))) = cell.get() {
                    handle.abort();
                }
                removed += 1;
            }
        }
        if removed > 0 {
            self.refresh_ready_cache();
            log::info!("已回收 {} 个已下线服务的负载均衡器与订阅任务", removed);
        }
        removed
    }

    /// 遍历所有已懒加载的负载均衡器, 仅对启用且到达检查间隔的服务派生探测任务。
    pub async fn run_all_health_checks(&self) {
        let now = Instant::now();
        let lbs: Vec<Arc<ServiceLoadBalancer>> = self
            .ready_cache
            .load()
            .values()
            .filter(|lb| lb.try_acquire_health_check_slot(now))
            .cloned()
            .collect();
        if lbs.is_empty() {
            return;
        }

        let mut tasks = self.health_check_tasks.lock();
        while tasks.try_join_next().is_some() {}
        for lb in lbs {
            let sem = self.health_check_semaphore.clone();
            tasks.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    lb.release_health_check_slot();
                    return;
                };
                if let Err(panic) = std::panic::AssertUnwindSafe(lb.run_health_check_acquired())
                    .catch_unwind()
                    .await
                {
                    log::error!(
                        "健康检查任务 panic [service={}]: {:?}",
                        lb.service_name(),
                        panic
                    );
                }
            });
        }
    }

    /// 热切换服务级 LB 策略配置（原位原子替换，零驱逐、零状态丢失）。
    ///
    /// 先更新 `service_policies` 快照供后续冷路径懒加载读取，再遍历已就绪的
    /// [`ServiceLoadBalancer`] 原位调用 [`ServiceLoadBalancer::reconfigure_policy`]：
    /// - 保留已有实例列表、健康检查状态机、`active_conns` 与注册中心订阅；
    /// - 被移除显式策略的服务回落为默认的 `RoundRobin`；
    /// - 新配置新增显式策略但此前已按默认策略懒加载的服务直接原位切换为新策略。
    pub async fn apply_policies(&self, new_policies: HashMap<String, LbPolicy>) {
        // 关键顺序：先 store 新策略快照，再遍历已有 cells 原位切换，
        // 确保并发冷路径懒加载不会读到旧策略。
        self.service_policies.store(Arc::new(new_policies));
        let policies = self.service_policies.load();

        let mut updated = 0usize;
        for entry in self.cells.iter() {
            let svc = entry.key();
            if let Some(Ok((lb, _))) = entry.value().get() {
                let target_policy = policies.get(svc).copied().unwrap_or(LbPolicy::RoundRobin);
                if lb.reconfigure_policy(target_policy) {
                    updated += 1;
                    log::info!(
                        "LB 策略原位热更新: 服务 [{}] 已切换为 {:?}",
                        svc,
                        target_policy
                    );
                }
            }
        }

        if updated == 0 {
            log::debug!("负载均衡策略无实质变化,跳过切换");
        } else {
            log::info!("负载均衡策略热更新完成,共原位更新 {} 个已加载服务", updated);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_discovery::CompositeDiscoveryClient;
    use std::collections::HashMap as StdHashMap;

    fn svc_inst(id: &str) -> galax_discovery::ServiceInstance {
        galax_discovery::ServiceInstance {
            instance_id: id.to_string(),
            service_name: "X".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            weight: 100,
            metadata: StdHashMap::new(),
            sni_host: None,
        }
    }

    /// 首次 get_instances 失败、之后成功的 mock:模拟发现源瞬时不可达后恢复。
    /// 手动展开 #[async_trait] 的盒装 Future 签名(galax-lb 未依赖 async-trait 宏)。
    struct FlakyDiscoveryClient {
        attempts: std::sync::atomic::AtomicUsize,
        instances: Vec<galax_discovery::ServiceInstance>,
    }

    impl DiscoveryClient for FlakyDiscoveryClient {
        fn client_name(&self) -> &str {
            "Flaky"
        }

        fn client_id(&self) -> &str {
            "flaky"
        }

        fn get_instances<'life0, 'life1, 'async_trait>(
            &'life0 self,
            _service_name: &'life1 str,
        ) -> std::pin::Pin<
            Box<
                dyn Future<Output = Result<Vec<galax_discovery::ServiceInstance>>>
                    + Send
                    + 'async_trait,
            >,
        >
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move {
                if self
                    .attempts
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    == 0
                {
                    return Err(anyhow::anyhow!("Nacos 暂不可达"));
                }
                Ok(self.instances.clone())
            })
        }

        fn get_services<'life0, 'async_trait>(
            &'life0 self,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<Vec<String>>> + Send + 'async_trait>>
        where
            'life0: 'async_trait,
            Self: 'async_trait,
        {
            Box::pin(async move { Ok(vec![]) })
        }
    }

    #[tokio::test]
    async fn test_lazy_load_failure_not_cached_then_recovers() {
        // 回归:首次构建失败(首拉全源失败)必须返回 Err 且不缓存,
        // 下次请求重新走懒加载直到成功,不得把失败结果固化进 OnceCell。
        let flaky = Arc::new(FlakyDiscoveryClient {
            attempts: std::sync::atomic::AtomicUsize::new(0),
            instances: vec![svc_inst("1")],
        }) as Arc<dyn DiscoveryClient>;
        let composite: Arc<dyn DiscoveryClient> =
            Arc::new(CompositeDiscoveryClient::new(vec![flaky]));
        let reg = LoadBalancerRegistry::new(StdHashMap::new());
        reg.set_discovery_client(composite);

        let first = reg.get_or_create_load_balancer("X").await;
        assert!(
            first.is_err(),
            "全部源首拉失败时必须返回 Err,不得缓存空列表"
        );

        let second = reg.get_or_create_load_balancer("X").await;
        assert!(second.is_ok(), "失败不缓存,下个请求必须重试成功");
    }

    /// 构造一个空服务的最小 DiscoveryClient,用于测试 apply_policies 顺序
    fn empty_discovery() -> Arc<dyn DiscoveryClient> {
        Arc::new(galax_discovery::StaticDiscoveryClient::new(
            "test-static".to_string(),
            StdHashMap::new(),
        ))
    }

    #[tokio::test]
    async fn test_apply_policies_changed_strategy_updates_in_place() {
        let mut init_p = StdHashMap::new();
        init_p.insert("X".to_string(), LbPolicy::RoundRobin);
        let reg = LoadBalancerRegistry::new(init_p);
        reg.set_discovery_client(empty_discovery());

        let lb1 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("create ok");
        assert_eq!(lb1.policy(), LbPolicy::RoundRobin);

        let mut new_p = StdHashMap::new();
        new_p.insert("X".to_string(), LbPolicy::Random);
        reg.apply_policies(new_p).await;

        let lb2 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("recreate ok");
        assert!(
            Arc::ptr_eq(&lb1, &lb2),
            "原位热更新不应驱逐 LB 实例，新旧 Arc 应指向同一实例"
        );
        assert_eq!(lb2.policy(), LbPolicy::Random, "策略必须原位生效为 Random");
    }

    #[tokio::test]
    async fn test_apply_policies_unchanged_strategy_keeps_instance() {
        let mut init_p = StdHashMap::new();
        init_p.insert("Y".to_string(), LbPolicy::RoundRobin);
        let reg = LoadBalancerRegistry::new(init_p);
        reg.set_discovery_client(empty_discovery());
        let lb1 = reg
            .get_or_create_load_balancer("Y")
            .await
            .expect("create ok");

        let mut same = StdHashMap::new();
        same.insert("Y".to_string(), LbPolicy::RoundRobin);
        reg.apply_policies(same).await;

        let lb2 = reg
            .get_or_create_load_balancer("Y")
            .await
            .expect("recreate ok");
        assert!(Arc::ptr_eq(&lb1, &lb2));
        assert_eq!(lb2.policy(), LbPolicy::RoundRobin);
    }

    #[tokio::test]
    async fn test_apply_policies_removed_service_falls_back_to_default_in_place() {
        let mut init_p = StdHashMap::new();
        init_p.insert("X".to_string(), LbPolicy::Random);
        let reg = LoadBalancerRegistry::new(init_p);
        reg.set_discovery_client(empty_discovery());
        let lb1 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("create ok");
        assert_eq!(lb1.policy(), LbPolicy::Random);

        reg.apply_policies(StdHashMap::new()).await;

        let lb2 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("recreate ok");
        assert!(Arc::ptr_eq(&lb1, &lb2));
        assert_eq!(
            lb2.policy(),
            LbPolicy::RoundRobin,
            "服务从策略表移除后应原位回落为默认策略 RoundRobin"
        );
    }

    #[tokio::test]
    async fn test_apply_policies_new_service_updates_previous_default_in_place() {
        let reg = LoadBalancerRegistry::new(StdHashMap::new());
        reg.set_discovery_client(empty_discovery());
        let lb1 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("create ok");
        assert_eq!(lb1.policy(), LbPolicy::RoundRobin);

        let mut new_p = StdHashMap::new();
        new_p.insert("X".to_string(), LbPolicy::Random);
        reg.apply_policies(new_p).await;

        let lb2 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("recreate ok");
        assert!(Arc::ptr_eq(&lb1, &lb2));
        assert_eq!(
            lb2.policy(),
            LbPolicy::Random,
            "新增显式策略必须原位覆盖已按默认策略懒加载的 LB"
        );
    }
}
