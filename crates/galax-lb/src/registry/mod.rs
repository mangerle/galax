mod health_loop;
#[cfg(test)]
mod tests;
mod watch;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arc_swap::ArcSwap;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use galax_discovery::DiscoveryClient;
use galax_model::{HealthCheckConfig, LbPolicy};

use crate::error::{LoadBalancerRegistryError, LoadBalancerRegistryResult};
use crate::health_check::{HealthProbeFactory, default_probe_factory};
use crate::metrics::LoadBalancerMetrics;
use crate::service_lb::ServiceLoadBalancer;
#[cfg(test)]
use watch::WatchGaugeGuard;
use watch::{
    LbWatchTaskHandle, LbWatchTaskParams, LoadBalancerCell, LoadBalancerRegistryInner,
    run_lb_watch_task,
};

/// 跨轮次主动健康检查全局最大并发探测服务数。
const MAX_CONCURRENT_HEALTH_CHECKS: usize = 32;
/// 跨轮次被动健康快照刷新全局最大并发阻塞重编数（与主动探测并发预算隔离）。
const MAX_CONCURRENT_PASSIVE_REFRESHES: usize = 32;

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
    /// 主动健康检查探针工厂（由宿主运行时注入，默认使用最小 TCP 探针）。
    probe_factory: Arc<dyn HealthProbeFactory>,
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
            probe_factory: default_probe_factory(),
            inner: Arc::new(LoadBalancerRegistryInner::new()),
            maintenance_tasks: parking_lot::Mutex::new(tokio::task::JoinSet::new()),
            shutdown: CancellationToken::new(),
        }
    }

    /// 注入自定义主动健康检查探针工厂（如 `galax-core` 提供的 Pingora 探针实现）。
    pub fn with_probe_factory(mut self, probe_factory: Arc<dyn HealthProbeFactory>) -> Self {
        self.probe_factory = probe_factory;
        self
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
        // 其余请求等待并共享结果;通过 did_init 确保仅唯一初始化者执行二次核对与缓存刷新。
        let did_init = AtomicBool::new(false);
        let result = cell
            .get_or_init(|| async {
                did_init.store(true, Ordering::Release);
                self.build_load_balancer(service_name, discovery_client.clone(), &cell)
                    .await
            })
            .await;
        let is_initializer = did_init.load(Ordering::Acquire);
        match result {
            Ok((lb, handle)) => {
                if !self.is_current_cell(service_name, &cell) {
                    if is_initializer {
                        // 初始化期间 cell 已被 GC 回收或替换，刚派生的 watch 任务不能继续存活
                        handle.abort();
                        log::warn!(
                            "服务 [{}] 初始化完成时 cell 已被回收，放弃本次构建并中止 watch 任务",
                            service_name
                        );
                    }
                    return Err(LoadBalancerRegistryError::RemovedDuringInitialization {
                        service_name: service_name.to_string(),
                    });
                }
                if is_initializer {
                    // 仅初始化者二次核对策略与健康检查配置并刷新缓存，避免并发等待请求重复全表重建。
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
                }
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
            Arc::clone(&self.probe_factory),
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
        self.gc_unused_where(|service| active_services.contains(service))
    }

    /// 按活跃判定闭包回收已下线服务，避免调用方为组合多个索引而构造临时服务名集合。
    pub fn gc_unused_where<F>(&self, is_active: F) -> usize
    where
        F: Fn(&str) -> bool,
    {
        let stale_keys: Vec<String> = self
            .inner
            .cells
            .iter()
            .filter(|entry| !is_active(entry.key()))
            .map(|entry| entry.key().clone())
            .collect();
        if stale_keys.is_empty() {
            return 0;
        }
        let mut removed = Vec::new();
        let mut aborted_tasks = Vec::new();
        for key in stale_keys {
            if !is_active(&key)
                && let Some((_, cell)) = self.inner.cells.remove(&key)
            {
                if let Some(Ok((_, handle))) = cell.get()
                    && let Some(join_handle) = handle.take_aborted()
                {
                    aborted_tasks.push(join_handle);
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
                    // 先等待 watch 任务真正退出（释放其持有的发现快照接收端），再退订发现源；
                    // 否则 abort 尚未被调度时 receiver_count 仍大于 0，unwatch 会被跳过并遗留死通道。
                    for join_handle in aborted_tasks {
                        let _ = join_handle.await;
                    }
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
    pub fn apply_policies(&self, new_policies: HashMap<String, LbPolicy>) {
        // 关键顺序：先 store 新策略快照，再遍历已有 cells 原位切换，
        // 确保并发冷路径懒加载不会读到旧策略。
        self.service_policies.store(Arc::new(new_policies));
        let policies = self.service_policies.load_full();
        // 先收集已就绪的 LB 句柄并释放 DashMap 分片读 Guard，再逐个执行可能涉及同步编译的
        // reconfigure_policy，避免持分片锁编译阻塞同分片实例写入、GC 或其他策略切换。
        let loaded: Vec<(String, Arc<ServiceLoadBalancer>)> = self
            .inner
            .cells
            .iter()
            .filter_map(|entry| match entry.value().get() {
                Some(Ok((lb, _))) if !lb.is_watch_closed() => {
                    Some((entry.key().clone(), lb.clone()))
                }
                _ => None,
            })
            .collect();

        let mut updated = 0usize;
        for (svc, lb) in loaded {
            let target_policy = policies.get(&svc).copied().unwrap_or(LbPolicy::RoundRobin);
            if lb.reconfigure_policy(target_policy) {
                updated += 1;
                log::info!(
                    "LB 策略原位热更新: 服务 [{}] 已切换为 {:?}",
                    svc,
                    target_policy
                );
            }
        }

        if updated == 0 {
            log::debug!("负载均衡策略无实质变化,跳过切换");
        } else {
            log::info!("负载均衡策略热更新完成,共原位更新 {} 个已加载服务", updated);
        }
    }
}
