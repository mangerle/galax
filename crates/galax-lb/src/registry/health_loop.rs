use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use futures::FutureExt;
use futures::StreamExt;
use galax_model::HealthCheckConfig;

use super::{LoadBalancerRegistry, MAX_CONCURRENT_HEALTH_CHECKS};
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

        // 遍历所有已懒加载的 cells，对变更的服务原位更新健康检查器
        let mut updated = 0usize;
        for entry in self.inner.cells.iter() {
            let svc = entry.key();
            if let Some(Ok((lb, _))) = entry.value().get() {
                if lb.is_watch_closed() {
                    continue;
                }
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

    /// 遍历所有已懒加载的负载均衡器，仅对启用且到达检查间隔的服务执行探测。
    ///
    /// 使用惰性 stream 与 `buffer_unordered` 直接在受管 Future 内限制并发，
    /// 不再为每个到期服务派生一个等待信号量的任务，避免大规模服务场景下任务堆积。
    /// 槽位抢占在并发流项真正被 poll 时执行并持有 RAII 守卫，确保被取消或尚在排队的项
    /// 不会遗留 `check_in_progress` 占用。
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
                // 先消费请求热路径置位的被动健康脏快照，再执行本轮到期的主动探测。
                lb.flush_passive_refresh_off_thread().await;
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
}
