mod health_loop;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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

/// 跨轮次健康检查全局最大并发探测服务数。
const MAX_CONCURRENT_HEALTH_CHECKS: usize = 32;
/// 服务实例 watch 重连单次建连超时。
const WATCH_RECONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// 任务退出时统一清理 watch 连接状态指标。
struct WatchGaugeGuard {
    service: String,
    metrics: Arc<LoadBalancerMetrics>,
}

impl Drop for WatchGaugeGuard {
    fn drop(&mut self) {
        // 移除标签序列而非置 0，避免已回收服务在 Prometheus 中永久残留 0 值时间序列
        let _ = self
            .metrics
            .watch_connected
            .remove_label_values(&[&self.service]);
    }
}

/// 负载均衡器注册表，负责管理所有微服务的 [`ServiceLoadBalancer`] 实例。
///
/// - 首次访问某个服务时通过 [`OnceCell`] 做 SingleFlight 懒加载；
/// - 服务级 LB 策略保存在 [`ArcSwap`] 中，可通过 [`apply_policies`](Self::apply_policies)
///   在运行时热切换；策略变更会驱逐对应服务的旧 LB 实例，使新策略即时生效。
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
    /// 服务名 → [`OnceCell`]<LB> 的并发映射,单字段同时承担「热路径读」与「懒加载初始化」职责。
    cells: DashMap<String, LoadBalancerCell>,
    /// 已就绪服务的无锁只读快照缓存（供数据面 O(1) 纯无锁查找，免去 DashMap 分片锁竞争）。
    ready_cache: ArcSwap<HashMap<String, Arc<ServiceLoadBalancer>>>,
    /// 串行化 `ready_cache` 刷新，防止并发创建与 GC 互相覆盖快照。
    ready_cache_lock: parking_lot::Mutex<()>,
    /// 纳管退订、旧订阅清理等后台维护任务，禁止裸 spawn 后丢弃句柄。
    maintenance_tasks: parking_lot::Mutex<tokio::task::JoinSet<()>>,
    /// 实例订阅任务共享的停机令牌，使重连退避能够响应优雅停机。
    shutdown: CancellationToken,
}

impl Drop for LoadBalancerRegistry {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.maintenance_tasks.lock().abort_all();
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
            cells: DashMap::new(),
            ready_cache: ArcSwap::new(Arc::new(HashMap::new())),
            ready_cache_lock: parking_lot::Mutex::new(()),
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
    #[inline]
    pub fn get_ready(&self, service_name: &str) -> Option<Arc<ServiceLoadBalancer>> {
        self.ready_cache.load().get(service_name).cloned()
    }

    /// 刷新 `ready_cache` 无锁快照（在构建、GC 回收等冷路径串行调用）。
    fn refresh_ready_cache(&self) {
        let _guard = self.ready_cache_lock.lock();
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
        let mut map = HashMap::with_capacity(self.cells.len());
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
    ) -> LoadBalancerRegistryResult<Arc<ServiceLoadBalancer>> {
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
            .ok_or_else(|| LoadBalancerRegistryError::DiscoveryClientMissing {
                service_name: service_name.to_string(),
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
            Ok((lb, handle)) => {
                if !self.is_current_cell(service_name, &cell) {
                    // 初始化期间 cell 已被 GC 回收或替换，刚派生的 watch 任务不能继续存活
                    handle.abort();
                    log::warn!(
                        "服务 [{}] 初始化完成时 cell 已被回收，放弃本次构建并中止 watch 任务",
                        service_name
                    );
                    return Err(LoadBalancerRegistryError::EvictedDuringInitialization {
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
                self.cells
                    .remove_if(service_name, |_, value| Arc::ptr_eq(value, &cell));
                Err(e.clone())
            }
        }
    }

    /// 判断指定 cell 是否仍是注册表当前纳管的实例。
    fn is_current_cell(&self, service_name: &str, cell: &LoadBalancerCell) -> bool {
        self.cells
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
                "服务 [{}] 在初始化期间已被回收或替换,放弃本次构建",
                service_name
            );
            return Err(LoadBalancerRegistryError::EvictedDuringInitialization {
                service_name: service_name.to_string(),
            });
        }

        let handle = LbWatchTaskHandle::new(tokio::spawn(run_lb_watch_task(LbWatchTaskParams {
            service: service_name.to_string(),
            lb: lb.clone(),
            rx,
            discovery_client: discovery_client.clone(),
            metrics: self.metrics.clone(),
            shutdown: self.shutdown.clone(),
        })));

        Ok((lb, handle))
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
        let mut removed = Vec::new();
        for key in stale_keys {
            if !active_services.contains(&key)
                && let Some((_, cell)) = self.cells.remove(&key)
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

/// 负载均衡器实例 watch 消费任务参数对象。
struct LbWatchTaskParams {
    service: String,
    lb: Arc<ServiceLoadBalancer>,
    rx: tokio::sync::watch::Receiver<galax_discovery::InstanceSnapshot>,
    discovery_client: Arc<dyn DiscoveryClient>,
    metrics: Arc<LoadBalancerMetrics>,
    shutdown: CancellationToken,
}

/// 持续消费服务发现推送的实例快照并刷新对应负载均衡器。
///
/// 当上游为 `CompositeDiscoveryClient` 时，子发现源的断线重连由发现层统一处理，
/// 此处的重连兜底仅在直连单发现源或上游通道意外关闭时触发。
async fn run_lb_watch_task(params: LbWatchTaskParams) {
    let LbWatchTaskParams {
        service: svc,
        lb,
        mut rx,
        discovery_client,
        metrics,
        shutdown,
    } = params;
    let _gauge_guard = WatchGaugeGuard {
        service: svc.clone(),
        metrics: metrics.clone(),
    };
    metrics.watch_connected.with_label_values(&[&svc]).set(1);

    'watch: loop {
        let changed = tokio::select! {
            _ = shutdown.cancelled() => break,
            changed = rx.changed() => changed,
        };
        if changed.is_ok() {
            let new_instances = rx.borrow().clone();
            log::debug!(
                "接收到服务 [service={}] 的实例变更推送事件（实例 {} 个），正在刷新本地负载均衡器...",
                svc,
                new_instances.len()
            );
            lb.update_instances_snapshot(&new_instances);
            continue;
        }

        metrics.watch_connected.with_label_values(&[&svc]).set(0);
        log::warn!("服务 [{}] 的实例变更 watch 已断开，开始自动重连", svc);
        let mut retry_delay = std::time::Duration::from_secs(1);

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break 'watch,
                _ = tokio::time::sleep(retry_delay) => {}
            }
            metrics.watch_reconnects.inc();
            let attempt = tokio::select! {
                _ = shutdown.cancelled() => break 'watch,
                result = tokio::time::timeout(
                    WATCH_RECONNECT_TIMEOUT,
                    discovery_client.watch_service(&svc),
                ) => result,
            };
            match attempt {
                Ok(Ok(mut new_rx)) => {
                    let instances = new_rx.borrow_and_update().clone();
                    lb.update_instances_snapshot(&instances);
                    metrics.watch_connected.with_label_values(&[&svc]).set(1);
                    log::info!("服务 [{}] 的实例变更 watch 已恢复", svc);
                    rx = new_rx;
                    continue 'watch;
                }
                Ok(Err(e)) => {
                    metrics.watch_reconnect_failures.inc();
                    log::warn!(
                        "服务 [{}] 的实例变更 watch 重连失败，{} 秒后重试: {:?}",
                        svc,
                        retry_delay.as_secs(),
                        e
                    );
                }
                Err(_) => {
                    metrics.watch_reconnect_failures.inc();
                    log::warn!(
                        "服务 [{}] 的实例变更 watch 重连超时({:?})，{} 秒后重试",
                        svc,
                        WATCH_RECONNECT_TIMEOUT,
                        retry_delay.as_secs()
                    );
                }
            }
            retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(30));
        }
    }
    log::debug!("服务 [{}] 实例变更 watch 监听任务已退出", svc);
}
