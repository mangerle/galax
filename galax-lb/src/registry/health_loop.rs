use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use futures::FutureExt;
use galax_common::HealthCheckConfig;

use super::LoadBalancerRegistry;
use crate::service_lb::ServiceLoadBalancer;

impl LoadBalancerRegistry {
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

    /// 遍历所有已懒加载的负载均衡器, 仅对启用且到达检查间隔的服务派生探测任务。
    pub async fn run_all_health_checks(&self) {
        let mut tasks = self.health_check_tasks.lock();
        while tasks.try_join_next().is_some() {}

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
        for lb in lbs {
            let sem = self.health_check_semaphore.clone();
            let shutdown = self.shutdown.clone();
            tasks.spawn(async move {
                let permit = tokio::select! {
                    permit = sem.acquire_owned() => permit,
                    _ = shutdown.cancelled() => {
                        lb.release_health_check_slot();
                        return;
                    }
                };
                let Ok(_permit) = permit else {
                    lb.release_health_check_slot();
                    return;
                };
                tokio::select! {
                    _ = shutdown.cancelled() => {}
                    result = std::panic::AssertUnwindSafe(lb.run_health_check_acquired()).catch_unwind() => {
                        if let Err(panic) = result {
                            log::error!(
                                "健康检查任务 panic [service={}]: {:?}",
                                lb.service_name(),
                                panic
                            );
                        }
                    }
                }
            });
        }
    }
}
