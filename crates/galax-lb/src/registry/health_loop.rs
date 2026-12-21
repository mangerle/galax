use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use futures::FutureExt;
use futures::StreamExt;
use galax_model::HealthCheckConfig;

use super::{LoadBalancerRegistry, MAX_CONCURRENT_HEALTH_CHECKS, MAX_CONCURRENT_PASSIVE_REFRESHES};
use crate::service_lb::ServiceLoadBalancer;

impl LoadBalancerRegistry {
    /// 更新服务级的健康检查配置。
    /// 已存在的 LB 实例通过 [`ServiceLoadBalancer::reconfigure_health_check`] 原位热更新，
    /// 不驱逐 LB、不丢失轮询位置与连接计数等内部状态。
    /// 尚未懒加载的服务仅更新配置快照，新 LB 构造时自动读取。
    pub fn apply_health_check_configs(&self, configs: HashMap<String, Option<HealthCheckConfig>>) {
        let old = self.health_check_configs.load_full();

        // 先 store 新配置，保证后续懒加载读取最新值
        self.health_check_configs.store(Arc::new(configs));

        // store 后配置稳定，循环外 load 一次复用，避免每轮重复 load
        let new_configs = self.health_check_configs.load();

        // 先收集待更新项再释放 DashMap 分片读 Guard，防止在读守卫内获取 lb 写锁。
        let pending_updates: Vec<(Arc<ServiceLoadBalancer>, Option<HealthCheckConfig>)> = self
            .inner
            .cells
            .iter()
            .filter_map(|entry| {
                let svc = entry.key();
                let Some(Ok((lb, _))) = entry.value().get() else {
                    return None;
                };
                if lb.is_watch_closed() {
                    return None;
                }
                let old_cfg = old.get(svc).and_then(|c| c.as_ref());
                let new_cfg = new_configs.get(svc).and_then(|c| c.as_ref());
                (old_cfg != new_cfg).then(|| (Arc::clone(lb), new_cfg.cloned()))
            })
            .collect();

        let updated = pending_updates.len();
        for (lb, new_cfg) in pending_updates {
            lb.reconfigure_health_check(new_cfg.as_ref());
        }

        if updated > 0 {
            log::info!(
                "健康检查配置热更新完成，共原位更新 {} 个已懒加载的服务",
                updated
            );
        }
    }

    /// 遍历所有已懒加载的负载均衡器，仅对启用且到达检查间隔的服务执行探测。
    ///
    /// 使用惰性 stream 与 `buffer_unordered` 直接在受管 Future 内限制并发，
    /// 不再为每个到期服务派生一个等待信号量的任务，避免大规模服务场景下任务堆积。
    /// 槽位抢占在并发流项真正被 poll 时执行并持有 RAII 守卫，确保被取消或尚在排队的项
    /// 不会遗留 `check_in_progress` 占用。
    /// 被动健康脏快照由独立周期任务调用 [`Self::flush_all_passive_refreshes`] 消费，
    /// 不占用本方法的健康检查并发槽位，避免慢主动探测阻塞被动摘除/恢复刷新。
    pub async fn run_all_health_checks(&self) {
        let lbs: Vec<Arc<ServiceLoadBalancer>> = self
            .inner
            .ready_cache
            .load()
            .values()
            .filter(|lb| !lb.is_watch_closed())
            .cloned()
            .collect();
        if lbs.is_empty() {
            return;
        }

        futures::stream::iter(lbs)
            .map(|lb| async move {
                let Some(_slot) = lb.try_acquire_health_check_slot(Instant::now()) else {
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
            })
            .buffer_unordered(MAX_CONCURRENT_HEALTH_CHECKS)
            .collect::<Vec<_>>()
            .await;
    }

    /// 遍历所有已懒加载且存在被动健康脏标记的负载均衡器，将健康快照重编卸载到阻塞线程池。
    ///
    /// 由控制面被动健康刷新循环按独立周期调用，并使用单独的并发预算
    /// [`MAX_CONCURRENT_PASSIVE_REFRESHES`]：只扫描 `ready_cache` 中各服务的原子脏标记，
    /// 未置脏的服务不会进入阻塞重编流程；慢主动探测也不会占满其并发槽位而阻塞被动摘除/恢复。
    pub async fn flush_all_passive_refreshes(&self) {
        let lbs: Vec<Arc<ServiceLoadBalancer>> = self
            .inner
            .ready_cache
            .load()
            .values()
            .filter(|lb| !lb.is_watch_closed() && lb.has_pending_passive_refresh())
            .cloned()
            .collect();
        if lbs.is_empty() {
            return;
        }

        futures::stream::iter(lbs)
            .map(|lb| async move {
                lb.flush_passive_refresh_off_thread().await;
            })
            .buffer_unordered(MAX_CONCURRENT_PASSIVE_REFRESHES)
            .collect::<Vec<_>>()
            .await;
    }
}
