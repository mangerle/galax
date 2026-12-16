mod health_loop;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use dashmap::DashMap;
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use galax_discovery::DiscoveryClient;
use galax_model::{HealthCheckConfig, LbPolicy};

use crate::error::{LoadBalancerRegistryError, LoadBalancerRegistryResult};
use crate::metrics::LoadBalancerMetrics;
use crate::service_lb::ServiceLoadBalancer;

/// 单服务的懒加载 cell:OnceCell 内保存 `Result<LB + watch 转发任务句柄>`,
/// 构建失败时调用方移除 cell 使下次请求重试。
type LoadBalancerCell =
    Arc<OnceCell<LoadBalancerRegistryResult<(Arc<ServiceLoadBalancer>, LbWatchTaskHandle)>>>;

/// watch 转发任务句柄包装器：随所属 cell 析构自动中止后台任务。
///
/// # 设计原理（Why）
/// 后台 watch 任务脱离注册表生命周期会成为孤儿任务，长期占用发现源订阅与指标标签；
/// 将 `JoinHandle` 封装为 RAII 句柄后，无论 cell 被 GC 回收、初始化失败还是等待者被取消，
/// 只要 cell 结果被释放就会终止对应任务，不依赖手工清理路径覆盖所有分支。
struct LbWatchTaskHandle {
    handle: JoinHandle<()>,
}

impl LbWatchTaskHandle {
    fn new(handle: JoinHandle<()>) -> Self {
        Self { handle }
    }

    fn abort(&self) {
        self.handle.abort();
    }
}

impl Drop for LbWatchTaskHandle {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// 注册表共享核心状态：由注册表与 watch 任务共同持有，使订阅终止清理无需额外后台任务。
///
/// # 设计原理（Why）
/// watch 任务在发现通道关闭时需要立即回收对应 cell 并刷新无锁快照；将 cell 表与
/// `ready_cache` 收口到共享内核后，后台任务可直接执行条件删除，不依赖额外消息通道或
/// 延迟到下一次请求才清理，同时保持 `LoadBalancerRegistry` 外部接口不变。
struct LoadBalancerRegistryInner {
    cells: DashMap<String, LoadBalancerCell>,
    ready_cache: ArcSwap<HashMap<String, Arc<ServiceLoadBalancer>>>,
    ready_cache_lock: parking_lot::Mutex<()>,
    next_watch_generation: AtomicU64,
    active_watch_generations: parking_lot::Mutex<HashMap<String, u64>>,
}

impl LoadBalancerRegistryInner {
    fn new() -> Self {
        Self {
            cells: DashMap::new(),
            ready_cache: ArcSwap::new(Arc::new(HashMap::new())),
            ready_cache_lock: parking_lot::Mutex::new(()),
            next_watch_generation: AtomicU64::new(0),
            active_watch_generations: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    fn active_balancers(&self) -> HashMap<String, Arc<ServiceLoadBalancer>> {
        let mut map = HashMap::with_capacity(self.cells.len());
        for entry in self.cells.iter() {
            if let Some(Ok((lb, _))) = entry.value().get()
                && !lb.is_watch_closed()
            {
                map.insert(entry.key().clone(), lb.clone());
            }
        }
        map
    }

    fn refresh_ready_cache(&self) {
        let _guard = self.ready_cache_lock.lock();
        self.ready_cache.store(Arc::new(self.active_balancers()));
    }

    /// 仅回收与指定负载均衡器指针一致的终止订阅 cell，避免误删重建后的新实例。
    fn remove_terminated(&self, service_name: &str, lb: &Arc<ServiceLoadBalancer>) {
        let removed = self.cells.remove_if(service_name, |_, cell| {
            cell.get().is_some_and(
                |result| matches!(result, Ok((current, _)) if Arc::ptr_eq(current, lb)),
            )
        });
        if removed.is_some() {
            self.refresh_ready_cache();
        }
    }

    /// 登记一次 watch 任务启动并返回代际编号，用于隔离新旧任务的指标标签清理。
    fn begin_watch(&self, service_name: &str) -> u64 {
        let generation = self.next_watch_generation.fetch_add(1, Ordering::Relaxed);
        self.active_watch_generations
            .lock()
            .insert(service_name.to_string(), generation);
        generation
    }

    /// 仅当指定代际仍为当前活跃代际时移除记录并返回 `true`。
    fn finish_watch(&self, service_name: &str, generation: u64) -> bool {
        let mut active = self.active_watch_generations.lock();
        if active.get(service_name).copied() == Some(generation) {
            active.remove(service_name);
            true
        } else {
            false
        }
    }
}

/// 跨轮次健康检查全局最大并发探测服务数。
const MAX_CONCURRENT_HEALTH_CHECKS: usize = 32;

/// 任务退出时统一清理 watch 连接状态指标。
struct WatchGaugeGuard {
    service: String,
    metrics: Arc<LoadBalancerMetrics>,
    registry: Arc<LoadBalancerRegistryInner>,
    generation: u64,
}

impl Drop for WatchGaugeGuard {
    fn drop(&mut self) {
        // 仅在当前代际仍归属本任务时移除标签序列，防止旧任务退出误删新任务已发布的指标
        if self.registry.finish_watch(&self.service, self.generation) {
            let _ = self
                .metrics
                .watch_connected
                .remove_label_values(&[&self.service]);
        }
    }
}

/// 负载均衡器注册表，负责管理所有微服务的 [`ServiceLoadBalancer`] 实例。
///
/// - 首次访问某个服务时通过 [`OnceCell`] 做 SingleFlight 懒加载；
/// - 服务级 LB 策略保存在 [`ArcSwap`] 中，可通过 [`apply_policies`](Self::apply_policies)
///   在运行时热切换；策略变更对已就绪服务原位重配，保留已有运行状态。
pub struct LoadBalancerRegistry {
    /// 当前实例独立的 Prometheus 指标。
    metrics: Arc<LoadBalancerMetrics>,
    /// 服务发现客户端抽象,启动时由控制面注入(OnceCell 延迟)。
    discovery_client: OnceCell<Arc<dyn DiscoveryClient>>,
    /// 服务名 → 负载均衡策略 的映射。使用 [`ArcSwap`] 使得热路径读取无锁,
    /// [`apply_policies`](Self::apply_policies) 通过整体替换完成原子更新。
    service_policies: ArcSwap<HashMap<String, LbPolicy>>,
    /// 服务名 → 健康检查配置 的映射, 用于懒加载时构建健康检查器。
    /// 为 `None` 表示该服务不启用健康检查。
    health_check_configs: ArcSwap<HashMap<String, Option<HealthCheckConfig>>>,
    /// 注册表共享内核：统一承载 cell 表、无锁 ready_cache 与 watch 任务代际状态。
    inner: Arc<LoadBalancerRegistryInner>,
    /// 纳管退订、旧订阅清理等后台维护任务，禁止裸 spawn 后丢弃句柄。
    maintenance_tasks: parking_lot::Mutex<tokio::task::JoinSet<()>>,
    /// 实例订阅任务共享的停机令牌，使 watch 任务与维护任务能够响应优雅停机。
    shutdown: CancellationToken,
}

impl Drop for LoadBalancerRegistry {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.maintenance_tasks.lock().abort_all();
        for entry in self.inner.cells.iter() {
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
        Self::with_metrics(service_policies, Arc::new(LoadBalancerMetrics::default()))
    }

    /// 使用显式实例指标创建注册表。
    pub fn with_metrics(
        service_policies: HashMap<String, LbPolicy>,
        metrics: Arc<LoadBalancerMetrics>,
    ) -> Self {
        Self {
            metrics,
            discovery_client: OnceCell::new(),
            service_policies: ArcSwap::new(Arc::new(service_policies)),
            health_check_configs: ArcSwap::new(Arc::new(HashMap::new())),
            inner: Arc::new(LoadBalancerRegistryInner::new()),
            maintenance_tasks: parking_lot::Mutex::new(tokio::task::JoinSet::new()),
            shutdown: CancellationToken::new(),
        }
    }

    /// 通知实例订阅、健康检查与维护任务停止并退出。
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.maintenance_tasks.lock().abort_all();
    }

    /// 返回当前实例的负载均衡指标快照。
    pub fn metrics(&self) -> Arc<LoadBalancerMetrics> {
        self.metrics.clone()
    }

    /// 热路径无锁查找已就绪的服务级负载均衡器（直接读取 `ready_cache`）。
    ///
    /// 订阅已终止的负载均衡器不会返回，调用方按未命中走懒加载重建路径。
    #[inline]
    pub fn get_ready(&self, service_name: &str) -> Option<Arc<ServiceLoadBalancer>> {
        let lb = self.inner.ready_cache.load().get(service_name).cloned()?;
        (!lb.is_watch_closed()).then_some(lb)
    }

    /// 刷新 `ready_cache` 无锁快照（在构建、GC 回收等冷路径串行调用）。
    fn refresh_ready_cache(&self) {
        self.inner.refresh_ready_cache();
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
        self.inner.active_balancers()
    }

    /// 获取或懒加载创建指定微服务的负载均衡器。
    pub async fn get_or_create_load_balancer(
        &self,
        service_name: &str,
    ) -> LoadBalancerRegistryResult<Arc<ServiceLoadBalancer>> {
        // 热路径:DashMap 分片读 + OnceCell::get 无锁读,命中即返回。
        // Ref 在 and_then 闭包内完成 get+clone 即 drop,不跨 await 持有分片读锁。
        let existing = self.inner.cells.get(service_name).and_then(|entry| {
            entry
                .get()
                .and_then(|r| r.as_ref().ok().map(|(lb, _)| lb.clone()))
        });
        if let Some(lb) = existing {
            if !lb.is_watch_closed() {
                return Ok(lb);
            }
            // 订阅已终止的缓存实例不可继续复用，回收后走冷路径重新建立订阅
            self.inner.remove_terminated(service_name, &lb);
        }

        // discovery_client 由后台 Service 在启动时注入;未注入时(空配置窗口期)快速失败。
        // 空配置窗口期无路由匹配,请求在 request_filter 阶段 404,不会进入此处。
        let discovery_client = self
            .discovery_client
            .get()
            .ok_or_else(|| LoadBalancerRegistryError::DiscoveryClientMissing {
                service_name: service_name.to_string(),
            })?
            .clone();

        // 冷路径:取出(或首次创建)该服务的 OnceCell。
        // 关键:只 clone 出 Arc<OnceCell> 后立即 drop Entry 写锁,避免跨 await 持有分片写锁。
        let cell = self
            .inner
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
            Ok((lb, handle)) => {
                if !self.is_current_cell(service_name, &cell) {
                    // 初始化期间 cell 已被 GC 回收或替换，刚派生的 watch 任务不能继续存活
                    handle.abort();
                    log::warn!(
                        "服务 [{}] 初始化完成时 cell 已被回收，放弃本次构建并中止 watch 任务",
                        service_name
                    );
                    return Err(LoadBalancerRegistryError::RemovedDuringInitialization {
                        service_name: service_name.to_string(),
                    });
                }
                // 二次核对策略与健康检查配置：防止 build_load_balancer 跨 await 期间并发热更新被跳过
                let latest_policy = self
                    .service_policies
                    .load()
                    .get(service_name)
                    .copied()
                    .unwrap_or(LbPolicy::RoundRobin);
                lb.reconfigure_policy(latest_policy);
                let latest_health = self
                    .health_check_configs
                    .load()
                    .get(service_name)
                    .and_then(|config| config.clone());
                lb.reconfigure_health_check(latest_health.as_ref());
                self.refresh_ready_cache();
                Ok(lb.clone())
            }
            Err(e) => {
                // 构建失败(首次拉取/订阅失败,无实例变更推送通道):移除 cell,
                // 下次请求重新走懒加载直到成功,修复「失败后永久 503」问题。
                // 通过 remove_if 在同一分片锁内完成指针身份校验与删除:
                // 构建期间其他请求可能已移除旧 cell 并重建出新 cell,分离的
                // 先查后删会在并发下误删新 cell、使并发构建成果丢失。
                self.inner
                    .cells
                    .remove_if(service_name, |_, value| Arc::ptr_eq(value, &cell));
                Err(e.clone())
            }
        }
    }

    /// 判断指定 cell 是否仍是注册表当前纳管的实例。
    fn is_current_cell(&self, service_name: &str, cell: &LoadBalancerCell) -> bool {
        self.inner
            .cells
            .get(service_name)
            .is_some_and(|entry| Arc::ptr_eq(entry.value(), cell))
    }

    /// 构建并初始化单个服务的负载均衡器,通过 `watch_service` 监听实例变更。
    /// 由 [`OnceCell::get_or_init`] 保证对同一服务全局只执行一次。
    async fn build_load_balancer(
        &self,
        service_name: &str,
        discovery_client: Arc<dyn DiscoveryClient>,
        cell: &LoadBalancerCell,
    ) -> LoadBalancerRegistryResult<(Arc<ServiceLoadBalancer>, LbWatchTaskHandle)> {
        log::info!(
            "首笔请求命中了服务 [{}] 的路由，启动懒加载初始化过程...",
            service_name
        );

        // 1. 单次建立 watch 变更监听并直接提取初始快照（消除多余 get_instances 调用与窗口吞快照）
        let mut rx = discovery_client
            .watch_service(service_name)
            .await
            .map_err(|source| LoadBalancerRegistryError::DiscoveryWatchFailed {
                service_name: service_name.to_string(),
                source,
            })?;
        let initial_instances = rx.borrow_and_update().clone();
        log::info!(
            "已成功为服务 [service={}] 建立实例变更 watch 监听（初始实例 {} 个）",
            service_name,
            initial_instances.len()
        );

        let policies = self.service_policies.load();
        let policy = policies
            .get(service_name)
            .copied()
            .unwrap_or(LbPolicy::RoundRobin);

        let hc_configs = self.health_check_configs.load();
        let hc_cfg = hc_configs.get(service_name).and_then(|c| c.as_ref());

        let lb = Arc::new(ServiceLoadBalancer::new_with_metrics(
            service_name.to_string(),
            &initial_instances,
            policy,
            hc_cfg,
            self.metrics.clone(),
        ));

        if !self.is_current_cell(service_name, cell) {
            log::warn!(
                "服务 [{}] 在初始化期间已被回收或替换,放弃本次构建并退订发现监听",
                service_name
            );
            drop(rx);
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                discovery_client.unwatch_service(service_name),
            )
            .await;
            return Err(LoadBalancerRegistryError::RemovedDuringInitialization {
                service_name: service_name.to_string(),
            });
        }

        let handle = LbWatchTaskHandle::new(tokio::spawn(run_lb_watch_task(LbWatchTaskParams {
            service: service_name.to_string(),
            lb: lb.clone(),
            rx,
            metrics: self.metrics.clone(),
            shutdown: self.shutdown.clone(),
            registry: self.inner.clone(),
        })));

        Ok((lb, handle))
    }

    /// 回收已下线服务（不在 `active_services` 中）的负载均衡器与 watch 转发任务。
    pub fn gc_unused(&self, active_services: &HashSet<String>) -> usize {
        let stale_keys: Vec<String> = self
            .inner
            .cells
            .iter()
            .filter(|entry| !active_services.contains(entry.key()))
            .map(|entry| entry.key().clone())
            .collect();
        if stale_keys.is_empty() {
            return 0;
        }
        let mut removed = Vec::new();
        for key in stale_keys {
            if !active_services.contains(&key)
                && let Some((_, cell)) = self.inner.cells.remove(&key)
            {
                if let Some(Ok((_, handle))) = cell.get() {
                    handle.abort();
                }
                removed.push(key);
            }
        }
        let count = removed.len();
        if count > 0 {
            self.refresh_ready_cache();
            if let Some(dc) = self.discovery_client.get().cloned()
                && tokio::runtime::Handle::try_current().is_ok()
            {
                let mut tasks = self.maintenance_tasks.lock();
                while tasks.try_join_next().is_some() {}
                tasks.spawn(async move {
                    for svc in removed {
                        if let Err(e) = dc.unwatch_service(&svc).await {
                            log::warn!("服务 [{}] 订阅回收失败: {:?}", svc, e);
                        }
                    }
                });
            }
            log::info!("已回收 {} 个已下线服务的负载均衡器与订阅任务", count);
        }
        count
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
        for entry in self.inner.cells.iter() {
            let svc = entry.key();
            if let Some(Ok((lb, _))) = entry.value().get() {
                if lb.is_watch_closed() {
                    continue;
                }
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

/// 负载均衡器实例 watch 消费任务参数对象。
struct LbWatchTaskParams {
    service: String,
    lb: Arc<ServiceLoadBalancer>,
    rx: tokio::sync::watch::Receiver<galax_discovery::InstanceSnapshot>,
    metrics: Arc<LoadBalancerMetrics>,
    shutdown: CancellationToken,
    registry: Arc<LoadBalancerRegistryInner>,
}

/// 持续消费服务发现推送的实例快照并刷新对应负载均衡器。
///
/// # 设计原理（Why）
/// 订阅维护与重连完全由发现层负责，本任务只消费已聚合的服务级快照。接收通道关闭代表
/// 订阅终态：正常停机时安静退出；运行期非预期关闭时标记负载均衡器不可用并条件回收注册表
/// cell，下一请求经懒加载重新建立订阅，避免在 LB 层重复维护重连状态机、错误重试已停机的
/// 发现客户端，以及在新旧任务交接期间遗留陈旧快照。
async fn run_lb_watch_task(params: LbWatchTaskParams) {
    let LbWatchTaskParams {
        service: svc,
        lb,
        mut rx,
        metrics,
        shutdown,
        registry,
    } = params;
    let generation = registry.begin_watch(&svc);
    let _gauge_guard = WatchGaugeGuard {
        service: svc.clone(),
        metrics: metrics.clone(),
        registry: registry.clone(),
        generation,
    };
    metrics.watch_connected.with_label_values(&[&svc]).set(1);

    loop {
        let changed = tokio::select! {
            _ = shutdown.cancelled() => break,
            changed = rx.changed() => changed,
        };
        match changed {
            Ok(()) => {
                let new_instances = rx.borrow().clone();
                log::debug!(
                    "接收到服务 [service={}] 的实例变更推送事件（实例 {} 个），正在刷新本地负载均衡器...",
                    svc,
                    new_instances.len()
                );
                lb.update_instances_snapshot(&new_instances);
            }
            Err(_) => {
                if shutdown.is_cancelled() {
                    break;
                }
                lb.mark_watch_closed();
                log::error!(
                    "服务 [{}] 的实例变更订阅通道已终止，回收负载均衡器并等待下一次请求重新建立订阅",
                    svc
                );
                registry.remove_terminated(&svc, &lb);
                break;
            }
        }
    }
    log::debug!("服务 [{}] 实例变更 watch 监听任务已退出", svc);
}
