use futures::FutureExt;
use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::sync::OnceCell;

use galax_common::HealthCheckConfig;
use galax_discovery::{CompositeDiscoveryClient, DiscoveryClient, SubscriptionToken};

use crate::load_balancer::{LbPolicy, ServiceLoadBalancer};

/// 单服务的懒加载 cell:OnceCell 内保存 `Result<LB + 订阅句柄>`,
/// 构建失败时调用方移除 cell 使下次请求重试。
type LoadBalancerCell = Arc<OnceCell<Result<(Arc<ServiceLoadBalancer>, SubscriptionToken)>>>;

/// 跨轮次健康检查全局最大并发探测服务数。
const MAX_CONCURRENT_HEALTH_CHECKS: usize = 32;

/// 负载均衡器注册表，负责管理所有微服务的 [`ServiceLoadBalancer`] 实例。
///
/// - 首次访问某个服务时通过 [`OnceCell`] 做 SingleFlight 懒加载；
/// - 服务级 LB 策略保存在 [`ArcSwap`] 中，可通过 [`apply_policies`](Self::apply_policies)
///   在运行时热切换；策略变更会驱逐对应服务的旧 LB 实例，使新策略即时生效。
pub struct LoadBalancerRegistry {
    /// 服务发现客户端,启动时由后台 Service 注入(OnceCell 延迟)。
    /// 延迟注入是为了让 Nacos 等依赖 Runtime 的客户端能在 Pingora Runtime 内构造,
    /// 避免在临时 Runtime 构造后因 Runtime 销毁导致长连接断开。
    discovery_client: OnceCell<Arc<CompositeDiscoveryClient>>,
    /// 服务名 → 负载均衡策略名 的映射。使用 [`ArcSwap`] 使得热路径读取无锁,
    /// [`apply_policies`](Self::apply_policies) 通过整体替换完成原子更新。
    service_policies: ArcSwap<HashMap<String, String>>,
    /// 服务名 → 健康检查配置 的映射, 用于懒加载时构建健康检查器。
    /// 为 `None` 表示该服务不启用健康检查。
    health_check_configs: ArcSwap<HashMap<String, Option<HealthCheckConfig>>>,
    /// 服务名 → [`OnceCell`]<LB> 的并发映射,单字段同时承担「热路径读」与「懒加载初始化」职责。
    ///
    /// - [`DashMap`] 分片锁:热路径读读并发,不串行化(原 `TokioMutex` 全局锁方案的天花板
    ///   约 42k QPS 即源于读写都串行);冷路径 `entry().or_insert_with()` 原子插入,无需 clone 整表。
    /// - [`OnceCell`] SingleFlight:并发首次访问只初始化一次,避免重复拉取实例 / 重复订阅变更回调。
    ///
    /// 相比「无锁读缓存 + 加锁初始化表」的双字段方案,单字段省去了两份映射的一致性维护
    /// (`get_or_create` 双写、`apply_policies` 双删),代价是热路径从纯无锁读降为分片读锁。
    /// cell 存 `Result`:构建失败(首次拉取/订阅失败)时调用方移除 cell 使下次请求重试,
    /// 避免「失败后永久 503 直到策略变更驱逐」。
    /// 值附带订阅句柄:驱逐时按句柄精确注销该 cell 自己注册的订阅,并发懒加载的
    /// 新 cell 持有新句柄,不会被误删(修复驱逐异步退订与懒加载新订阅的竞态)。
    cells: DashMap<String, LoadBalancerCell>,
    /// 跨轮次全局健康检查并发控制信号量（防止慢服务跨 tick 叠加突破并发上限）
    health_check_semaphore: Arc<tokio::sync::Semaphore>,
    /// 纳管全部健康检查探测任务的 JoinSet，Drop 时统一 abort，避免孤儿任务泄漏
    health_check_tasks: parking_lot::Mutex<tokio::task::JoinSet<()>>,
}

impl Drop for LoadBalancerRegistry {
    fn drop(&mut self) {
        self.health_check_tasks.lock().abort_all();
    }
}

impl Default for LoadBalancerRegistry {
    /// 空策略注册表:无初始服务策略、无服务发现客户端(后者由后台 Service 延迟注入)。
    fn default() -> Self {
        Self::new(HashMap::new())
    }
}

impl LoadBalancerRegistry {
    pub fn new(service_policies: HashMap<String, String>) -> Self {
        Self {
            discovery_client: OnceCell::new(),
            service_policies: ArcSwap::new(Arc::new(service_policies)),
            health_check_configs: ArcSwap::new(Arc::new(HashMap::new())),
            cells: DashMap::new(),
            health_check_semaphore: Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_HEALTH_CHECKS,
            )),
            health_check_tasks: parking_lot::Mutex::new(tokio::task::JoinSet::new()),
        }
    }

    /// 返回当前已就绪的服务级负载均衡器只读快照（用于数据面直查，避免每次请求加 DashMap 读锁）。
    pub fn snapshot_ready_lbs(&self) -> HashMap<String, Arc<ServiceLoadBalancer>> {
        self.cells
            .iter()
            .filter_map(|entry| match entry.value().get() {
                Some(Ok((lb, _))) => Some((entry.key().clone(), lb.clone())),
                _ => None,
            })
            .collect()
    }

    /// 注入服务发现客户端。由 `DynamicRouteDiscoveryService` 在 Pingora Runtime
    /// 内构造客户端后调用一次。重复注入会被忽略并告警。
    pub fn set_discovery_client(&self, client: Arc<CompositeDiscoveryClient>) {
        if self.discovery_client.set(client).is_err() {
            log::warn!("服务发现客户端已注入，重复注入请求已被忽略");
        }
    }

    /// 获取已注入的服务发现客户端(尚未注入时返回 None)。
    ///
    /// 供控制台等外部组件查询实时服务实例列表;注入由后台 Service 在启动时完成,
    /// 在注入完成前的窗口期返回 None,调用方需自行处理此情况。
    pub fn discovery_client(&self) -> Option<&Arc<CompositeDiscoveryClient>> {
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
        if let Some(lb) = self
            .cells
            .get(service_name)
            .and_then(|entry| entry.get().and_then(|r| r.as_ref().ok().cloned()))
            .map(|(lb, _)| lb)
        {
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
            Ok((lb, _)) => Ok(lb.clone()),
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

    /// 构建并初始化单个服务的负载均衡器,注册实例变更监听。
    /// 由 [`OnceCell::get_or_init`] 保证对同一服务全局只执行一次。
    /// 返回 (LB, 订阅句柄):句柄随 cell 一并保存,驱逐时按句柄精确注销。
    /// `cell` 为本次构建所属的 cell:孤儿判定按 Arc 指针身份进行。
    async fn build_load_balancer(
        &self,
        service_name: &str,
        discovery_client: Arc<dyn DiscoveryClient>,
        cell: &LoadBalancerCell,
    ) -> Result<(Arc<ServiceLoadBalancer>, SubscriptionToken)> {
        log::info!(
            "首笔请求命中了服务 [{}] 的路由，启动懒加载初始化过程...",
            service_name
        );

        // 1. 物理拉取：从注册中心获取第一批实例
        let initial_instances = match discovery_client.get_instances(service_name).await {
            Ok(list) => list,
            Err(e) => {
                // 首次拉取失败不缓存进 OnceCell，直接返回 Err 供调用方记录（避免双重日志）
                return Err(anyhow::anyhow!(
                    "首次拉取服务 [{service_name}] 实例失败: {e}"
                ));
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
                    "服务 [service={}] 配置了未知的负载均衡策略 [policy={:?}]，已回落到 round_robin",
                    service_name,
                    policy_str
                );
                LbPolicy::RoundRobin
            }
        };

        // 读取当前生效的健康检查配置
        let hc_configs = self.health_check_configs.load();
        let hc_cfg = hc_configs.get(service_name).and_then(|c| c.as_ref());

        let lb = Arc::new(ServiceLoadBalancer::new(
            service_name.to_string(),
            initial_instances,
            policy,
            hc_cfg,
        ));

        // 2. 注册变更监听
        let client_clone = discovery_client.clone();
        let lb_clone = lb.clone();
        let svc_name_str = service_name.to_string();

        let callback = Arc::new(move |new_instances: galax_discovery::InstanceSnapshot| {
            log::info!(
                "接收到服务 [service={}] 的实例变更推送事件，正在刷新本地负载均衡器...",
                svc_name_str
            );
            lb_clone.update_instances_snapshot(&new_instances);
        });

        let token = match client_clone.subscribe(service_name, callback).await {
            Ok(token) => token,
            Err(e) => {
                // 订阅失败不缓存进 OnceCell，返回 Err 供上层记录（避免双重日志）
                return Err(anyhow::anyhow!(
                    "为服务 [{service_name}] 注册实例变更订阅失败: {e}"
                ));
            }
        };
        log::info!("已成功为服务 [service={}] 注册事件监听器", service_name);

        // 订阅完成后复核:初始化期间若该服务已被策略驱逐(cells 移除),本 LB 是
        // 按旧策略构建的孤儿——其订阅回调持有本 LB 的 Arc 被保活,每次推送都做
        // 无意义刷新;Nacos 侧 unsubscribe 先于 subscribe 完成时幂等返回,
        // 不会注销这条刚注册的监听(无法自愈)。此处按句柄注销刚注册的订阅并返回 Err,
        // 使 get_or_init 结果不进入热路径,下次请求按新策略重新懒加载。
        // 按 Arc 指针身份判定孤儿:若 map 中已是并发懒加载重建的新 cell,
        // 本 cell 同样视为孤儿,避免把新 cell 误认作本次构建的 cell。
        let is_orphan = self
            .cells
            .get(service_name)
            .map(|entry| !Arc::ptr_eq(entry.value(), cell))
            .unwrap_or(true);
        if is_orphan {
            log::warn!(
                "服务 [{}] 在初始化期间已被策略驱逐,注销刚注册的订阅并放弃本次构建",
                service_name
            );
            if let Err(e) = client_clone.unsubscribe(service_name, &token).await {
                log::warn!("注销被驱逐服务 [{}] 的订阅失败: {:?}", service_name, e);
            }
            return Err(anyhow::anyhow!(
                "服务 [{service_name}] 在初始化期间已被策略驱逐"
            ));
        }

        Ok((lb, token))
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

    /// 遍历所有已懒加载的负载均衡器, 对每个执行一轮健康检查。
    ///
    /// 服务间并发执行(上限 32):服务数多时串行遍历会使单轮耗时远超健康检查
    /// tick(如 5s),检查积压、状态机翻转延迟;服务内部仍按各自 LB 的
    /// health_parallel 配置决定串行或并发探测(语义不变)。
    ///
    /// 每服务一轮检查独立 spawn、**不等待全部完成**:旧实现 JoinSet 等全部
    /// 轮次结束才返回,单个慢服务(串行探测下大实例表一轮可达数分钟)会把
    /// 整个健康检查系统拖成批量积压——其余服务的检查被整体推迟到慢服务
    /// 轮次结束,死实例的剔除与恢复检测延迟数分钟。各服务自身的 interval
    /// 门控(last_health_check_at)与 check_in_progress 保证轮次不重叠、不
    /// 超频,无需在调用侧等待;并发上限由共享信号量收敛(服务数多时防止
    /// 同时打向上游的探测洪峰)。
    pub async fn run_all_health_checks(&self) {
        // 先快照所有已就绪 LB(Arc clone 仅增引用计数),避免遍历期间跨 await
        // 持有 DashMap 分片读锁。
        let lbs: Vec<Arc<ServiceLoadBalancer>> = self
            .cells
            .iter()
            .filter_map(|entry| match entry.value().get() {
                Some(Ok((lb, _))) => Some(lb.clone()),
                _ => None,
            })
            .collect();

        let mut tasks = self.health_check_tasks.lock();
        while tasks.try_join_next().is_some() {}
        for lb in lbs {
            let sem = self.health_check_semaphore.clone();
            tasks.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return;
                };
                // 任务级 panic 用 catch_unwind 捕获:记日志暴露而非静默吞掉
                // (状态机翻转丢失会表现为健康列表停滞,无日志难排查)。
                // 每轮检查自愈:panic 只死本轮,下个 tick 重新执行。
                // AssertUnwindSafe:ServiceLoadBalancer 内部为 Mutex/ArcSwap,
                // 非 RefUnwindSafe——此处仅记录 panic 不触碰状态,单写者
                // (check_in_progress)已保证并发一致性,标注安全。
                if let Err(panic) = std::panic::AssertUnwindSafe(lb.run_health_check())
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
    pub async fn apply_policies(&self, new_policies: HashMap<String, String>) {
        // 关键顺序：先 store 新策略快照，再遍历已有 cells 原位切换，
        // 确保并发冷路径懒加载不会读到旧策略。
        self.service_policies.store(Arc::new(new_policies));
        let policies = self.service_policies.load();

        let mut updated = 0usize;
        for entry in self.cells.iter() {
            let svc = entry.key();
            if let Some(Ok((lb, _))) = entry.value().get() {
                let target_policy = match policies.get(svc).map(|s| s.as_str()) {
                    Some(raw) => match LbPolicy::from_policy_name(raw) {
                        Some(p) => p,
                        None => {
                            log::warn!(
                                "服务 [service={}] 热更新了未知的负载均衡策略 [policy={:?}]，已回落到 round_robin",
                                svc,
                                raw
                            );
                            LbPolicy::RoundRobin
                        }
                    },
                    None => LbPolicy::RoundRobin,
                };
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
    use std::collections::HashMap as StdHashMap;

    fn svc_inst(id: &str) -> galax_discovery::ServiceInstance {
        galax_discovery::ServiceInstance {
            instance_id: id.to_string(),
            service_name: "X".to_string(),
            ip: "127.0.0.1".to_string(),
            port: 8080,
            weight: 100,
            metadata: StdHashMap::new(),
            active_conns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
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
        let composite = Arc::new(CompositeDiscoveryClient::new(vec![flaky]));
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

    /// 构造一个空服务的最小 CompositeDiscoveryClient,用于测试 apply_policies 顺序
    fn empty_discovery() -> Arc<CompositeDiscoveryClient> {
        Arc::new(CompositeDiscoveryClient::new(vec![Arc::new(
            galax_discovery::StaticDiscoveryClient::new(
                "test-static".to_string(),
                StdHashMap::new(),
            ),
        )
            as Arc<dyn DiscoveryClient>]))
    }

    #[tokio::test]
    async fn test_apply_policies_changed_strategy_updates_in_place() {
        let mut init_p = StdHashMap::new();
        init_p.insert("X".to_string(), "round_robin".to_string());
        let reg = LoadBalancerRegistry::new(init_p);
        reg.set_discovery_client(empty_discovery());

        let lb1 = reg
            .get_or_create_load_balancer("X")
            .await
            .expect("create ok");
        assert_eq!(lb1.policy(), LbPolicy::RoundRobin);

        let mut new_p = StdHashMap::new();
        new_p.insert("X".to_string(), "random".to_string());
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
        assert!(Arc::ptr_eq(&lb1, &lb2));
        assert_eq!(lb2.policy(), LbPolicy::RoundRobin);
    }

    #[tokio::test]
    async fn test_apply_policies_removed_service_falls_back_to_default_in_place() {
        let mut init_p = StdHashMap::new();
        init_p.insert("X".to_string(), "random".to_string());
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
        new_p.insert("X".to_string(), "random".to_string());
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
