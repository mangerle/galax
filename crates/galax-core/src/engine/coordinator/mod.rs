use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use galax_model::{ServiceName, UpstreamTarget};
use galax_router::RouteRegistry;

use super::{CompiledRoute, Gateway, build_dynamic_routes};

mod apply;
mod discovery;
mod plan;

impl Gateway {
    fn handle_rebuild_failure(&self, context: &str, err: &anyhow::Error) {
        let prev = self
            .control
            .rebuild_fail_count
            .fetch_add(1, Ordering::Relaxed);
        self.engine.resources.metrics.config_rebuild_failures.inc();
        log::error!(
            "应用{}失败:重建 RouteRegistry 失败,保留旧状态(累计失败 {} -> {}): {:?}",
            context,
            prev,
            prev + 1,
            err
        );
    }

    /// 在没有数据面重建的情况下推进已应用本地修订号。
    ///
    /// 管理面用户变更不改变代理运行态，但配置仓库的权威版本已经前进。仅更新序号可以
    /// 让多实例状态视图保持准确，同时避免无关的路由或插件重编译。
    fn advance_applied_local_revision(&self, local_revision: u64, current_local_revision: u64) {
        if local_revision == 0 || local_revision <= current_local_revision {
            return;
        }
        self.engine.state.rcu(|state| {
            let mut next = (**state).clone();
            next.generation_id = next.generation_id.saturating_add(1);
            next.applied_local_revision = local_revision;
            Arc::new(next)
        });
        self.engine
            .resources
            .metrics
            .set_applied_local_revision(local_revision);
    }

    fn handle_rebuild_success(
        &self,
        merged_count: usize,
        base_routes_count: usize,
        discovered_count: usize,
    ) {
        self.mark_ready();
        self.engine
            .resources
            .metrics
            .routes_count
            .set(merged_count as i64);
        log::info!(
            "配置热更新成功:路由总数 {}，base 显式 {} 条, 自动发现服务共 {} 个, 实际生成兜底路由 {} 条",
            merged_count,
            base_routes_count,
            discovered_count,
            merged_count.saturating_sub(base_routes_count)
        );
    }
}

/// 收集当前路由表与发现列表中全部仍在使用的微服务名称集合，供 LB 注册表回收已下线服务。
fn collect_active_lb_services(
    route_registry: &RouteRegistry<CompiledRoute>,
    discovered: &HashSet<ServiceName>,
) -> HashSet<String> {
    let mut active = HashSet::with_capacity(discovered.len() + route_registry.route_count());
    for service_name in discovered {
        active.insert(service_name.as_str().to_string());
    }
    for entry in route_registry.entries().values() {
        if let UpstreamTarget::LoadBalance { service_name, .. } = &entry.route.target {
            active.insert(service_name.clone());
        }
    }
    active
}
