use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;

use galax_config::ChangeMask;
use galax_model::{RuntimeConfig, ServiceName};

use super::apply::{MAX_FULL_COMPILE_ATTEMPTS, extract_lb_configs};
use super::collect_active_lb_services;
use crate::engine::{
    FullBuildParams, Gateway, GatewayGeneration, PrefetchedOpenapi, collect_active_plugin_keys,
    try_build_state,
};

impl Gateway {
    /// 在阻塞线程池中编译全量运行快照。
    async fn compile_full_state(
        &self,
        config: Arc<RuntimeConfig>,
        discovered: Arc<HashSet<ServiceName>>,
        prev: Arc<GatewayGeneration>,
        prefetched: Arc<PrefetchedOpenapi>,
    ) -> anyhow::Result<(GatewayGeneration, usize)> {
        let default_paths = self.control.default_cert_paths.clone();
        let instance_cache = prev.runtime.plugin_instance_cache.clone();
        let lb_registry = prev.runtime.lb_registry.clone();
        tokio::task::spawn_blocking(move || {
            let default_paths = default_paths
                .as_ref()
                .map(|(cert, key)| (cert.as_str(), key.as_str()));
            try_build_state(FullBuildParams {
                base_config: config,
                discovered: &discovered,
                default_cert_paths: default_paths,
                prefetched: &prefetched,
                instance_cache: &instance_cache,
                global_timeouts: &prev.global_timeouts,
                lb_registry: &lb_registry,
                runtime: prev.runtime.clone(),
            })
        })
        .await
        .map_err(|error| anyhow::anyhow!("重建 state 任务 join 失败: {error}"))?
    }

    /// 应用动态配置 (全量重构)。
    ///
    /// `local_revision` 为配置仓库本地修订号；0 表示调用方没有可用序号。非零序号用于阻止晚到的
    /// 旧配置覆盖已应用的新配置。全量编译在状态锁外执行；若编译期间运行快照变化，会在
    /// 有界重试次数内基于新快照重编译。
    ///
    /// 返回 `Ok(())` 表示 state 已切换;`Err` 表示构建失败、旧 state 保留。
    ///
    /// # Errors
    /// 路由、插件、TLS、MCP 或服务发现配置构建失败时返回错误，并保持旧运行快照不变。
    pub async fn apply_dynamic(
        &self,
        config: Arc<RuntimeConfig>,
        local_revision: u64,
    ) -> Result<()> {
        let initial_local_revision = self.applied_local_revision();
        if local_revision != 0 && local_revision < initial_local_revision {
            log::debug!(
                "忽略晚到的全量配置快照 [local_revision={}，current={}]",
                local_revision,
                initial_local_revision
            );
            return Ok(());
        }
        let prefetched = Arc::new(galax_mcp::openapi::prefetch_openapi(&config).await);
        let base_routes_count = config.routes.len();
        let (new_policies, hc_configs) = extract_lb_configs(&config);
        for _ in 0..MAX_FULL_COMPILE_ATTEMPTS {
            let prev = self.engine.state.load_full();
            if local_revision != 0 && local_revision < prev.applied_local_revision {
                return Ok(());
            }
            let discovered = self.control.discovered_services.load_full();
            let compile_base = prev.clone();
            let (mut new_state, merged_count) = match self
                .compile_full_state(config.clone(), discovered.clone(), prev, prefetched.clone())
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    *self.control.pending_dirty_mask.lock() |= ChangeMask::FULL_RELOAD;
                    self.handle_rebuild_failure("动态配置", &error);
                    return Err(error);
                }
            };

            let _guard = self.control.state_mutex.lock().await;
            let current_local_revision = self.applied_local_revision();
            if local_revision != 0 && local_revision < current_local_revision {
                return Ok(());
            }
            let current_state = self.engine.state.load_full();
            if !Arc::ptr_eq(&current_state, &compile_base) {
                drop(_guard);
                continue;
            }

            let lb_registry = new_state.runtime.lb_registry.clone();
            lb_registry.apply_policies(new_policies.clone()).await;
            lb_registry
                .apply_health_check_configs(hc_configs.clone())
                .await;
            let active_services =
                collect_active_lb_services(&new_state.route_registry, &discovered);
            new_state.applied_local_revision = current_local_revision.max(local_revision);
            let plugin_instance_cache = new_state.runtime.plugin_instance_cache.clone();
            let new_state = Arc::new(new_state);
            self.engine
                .resources
                .metrics
                .set_applied_local_revision(new_state.applied_local_revision);
            let active_keys =
                collect_active_plugin_keys(&config.global_plugins, &new_state.route_registry);
            self.engine.state.store(new_state);
            self.engine.lb_registry().gc_unused(&active_services);
            plugin_instance_cache.cleanup_orphans(&active_keys);

            // 运行快照先提交；发现客户端构建可能包含网络 I/O，必须在释放状态锁后执行。
            *self.control.pending_dirty_mask.lock() = ChangeMask::DISCOVERY;
            drop(_guard);

            let discovery_ok = self.sync_discovery_sources(&config).await;
            {
                let mut dirty = self.control.pending_dirty_mask.lock();
                if discovery_ok {
                    dirty.remove(ChangeMask::DISCOVERY);
                } else {
                    *dirty |= ChangeMask::DISCOVERY;
                }
            }
            self.handle_rebuild_success(merged_count, base_routes_count, discovered.len());
            return Ok(());
        }

        *self.control.pending_dirty_mask.lock() |= ChangeMask::FULL_RELOAD;
        let error = anyhow::anyhow!(
            "全量配置编译连续 {} 次遇到并发状态变化",
            MAX_FULL_COMPILE_ATTEMPTS
        );
        self.handle_rebuild_failure("动态配置", &error);
        Err(error)
    }
}
