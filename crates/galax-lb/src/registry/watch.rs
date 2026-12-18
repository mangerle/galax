//! 负载均衡器实例懒加载 cell、共享注册表内核与发现变更 watch 消费协程。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arc_swap::ArcSwap;
use dashmap::DashMap;
use galax_discovery::InstanceSnapshot;
use tokio::sync::{OnceCell, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::LoadBalancerRegistryResult;
use crate::metrics::LoadBalancerMetrics;
use crate::service_lb::ServiceLoadBalancer;

/// 单服务的懒加载 cell：OnceCell 内保存 `Result<LB + watch 转发任务句柄>`，
/// 构建失败时调用方移除 cell 使下次请求重试。
pub(super) type LoadBalancerCell =
    Arc<OnceCell<LoadBalancerRegistryResult<(Arc<ServiceLoadBalancer>, LbWatchTaskHandle)>>>;

/// watch 转发任务句柄包装器：随所属 cell 析构自动中止后台任务。
///
/// # 设计原理（Why）
/// 后台 watch 任务脱离注册表生命周期会成为孤儿任务，长期占用发现源订阅与指标标签；
/// 将 `JoinHandle` 封装为 RAII 句柄后，无论 cell 被 GC 回收、初始化失败还是等待者被取消，
/// 只要 cell 结果被释放就会终止对应任务，不依赖手工清理路径覆盖所有分支。
pub(super) struct LbWatchTaskHandle {
    handle: parking_lot::Mutex<Option<JoinHandle<()>>>,
}

impl LbWatchTaskHandle {
    pub(super) fn new(handle: JoinHandle<()>) -> Self {
        Self {
            handle: parking_lot::Mutex::new(Some(handle)),
        }
    }

    pub(super) fn abort(&self) {
        if let Some(handle) = self.handle.lock().as_ref() {
            handle.abort();
        }
    }

    /// 中止并取出任务句柄，供调用方等待其完全退出后再执行下游退订。
    pub(super) fn take_aborted(&self) -> Option<JoinHandle<()>> {
        let mut guard = self.handle.lock();
        let handle = guard.take()?;
        handle.abort();
        Some(handle)
    }
}

impl Drop for LbWatchTaskHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.lock().take() {
            handle.abort();
        }
    }
}

/// 注册表共享核心状态：由注册表与 watch 任务共同持有，使订阅终止清理无需额外后台任务。
///
/// # 设计原理（Why）
/// watch 任务在发现通道关闭时需要立即回收对应 cell 并刷新无锁快照；将 cell 表与
/// `ready_cache` 收口到共享内核后，后台任务可直接执行条件删除，不依赖额外消息通道或
/// 延迟到下一次请求才清理，同时保持 `LoadBalancerRegistry` 外部接口不变。
pub(super) struct LoadBalancerRegistryInner {
    pub(super) cells: DashMap<String, LoadBalancerCell>,
    pub(super) ready_cache: ArcSwap<HashMap<String, Arc<ServiceLoadBalancer>>>,
    ready_cache_lock: parking_lot::Mutex<()>,
    next_watch_generation: AtomicU64,
    active_watch_generations: parking_lot::Mutex<HashMap<String, u64>>,
}

impl LoadBalancerRegistryInner {
    pub(super) fn new() -> Self {
        Self {
            cells: DashMap::new(),
            ready_cache: ArcSwap::new(Arc::new(HashMap::new())),
            ready_cache_lock: parking_lot::Mutex::new(()),
            next_watch_generation: AtomicU64::new(0),
            active_watch_generations: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn active_balancers(&self) -> HashMap<String, Arc<ServiceLoadBalancer>> {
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

    pub(super) fn refresh_ready_cache(&self) {
        let _guard = self.ready_cache_lock.lock();
        self.ready_cache.store(Arc::new(self.active_balancers()));
    }

    /// 仅回收与指定负载均衡器指针一致的终止订阅 cell，避免误删重建后的新实例。
    pub(super) fn remove_terminated(&self, service_name: &str, lb: &Arc<ServiceLoadBalancer>) {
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
    pub(super) fn begin_watch(&self, service_name: &str) -> u64 {
        let generation = self.next_watch_generation.fetch_add(1, Ordering::Relaxed);
        self.active_watch_generations
            .lock()
            .insert(service_name.to_string(), generation);
        generation
    }

    /// 仅当指定代际仍为当前活跃代际时移除记录并返回 `true`。
    pub(super) fn finish_watch(&self, service_name: &str, generation: u64) -> bool {
        let mut active = self.active_watch_generations.lock();
        if active.get(service_name).copied() == Some(generation) {
            active.remove(service_name);
            true
        } else {
            false
        }
    }
}

/// 任务退出时统一清理 watch 连接状态指标。
pub(super) struct WatchGaugeGuard {
    pub(super) service: String,
    pub(super) metrics: Arc<LoadBalancerMetrics>,
    pub(super) registry: Arc<LoadBalancerRegistryInner>,
    pub(super) generation: u64,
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

/// 负载均衡器实例 watch 消费任务参数对象。
pub(super) struct LbWatchTaskParams {
    pub(super) service: String,
    pub(super) lb: Arc<ServiceLoadBalancer>,
    pub(super) rx: watch::Receiver<InstanceSnapshot>,
    pub(super) metrics: Arc<LoadBalancerMetrics>,
    pub(super) shutdown: CancellationToken,
    pub(super) registry: Arc<LoadBalancerRegistryInner>,
}

/// 持续消费服务发现推送的实例快照并刷新对应负载均衡器。
///
/// # 设计原理（Why）
/// 订阅维护与重连完全由发现层负责，本任务只消费已聚合的服务级快照。接收通道关闭代表
/// 订阅终态：正常停机时安静退出；运行期非预期关闭时标记负载均衡器不可用并条件回收注册表
/// cell，下一请求经懒加载重新建立订阅，避免在 LB 层重复维护重连状态机、错误重试已停机的
/// 发现客户端，以及在新旧任务交接期间遗留陈旧快照。
pub(super) async fn run_lb_watch_task(params: LbWatchTaskParams) {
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
                lb.update_instances_snapshot_off_thread(new_instances).await;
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
