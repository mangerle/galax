use std::collections::HashSet;
use std::sync::Arc;

use galax_common::{RuntimeConfig, ServiceName};
use galax_config::DiscoveryDiff;
use galax_discovery::build_discovery_client_from_config;

use super::{Gateway, build_dynamic_routes, collect_active_lb_services};

impl Gateway {
    /// 锁外调用方使用的发现源同步入口：固定按 state -> discovery 锁顺序串行化。
    pub async fn sync_discovery_sources_safe(&self) -> bool {
        let _state_guard = self.control.state_mutex.lock().await;
        let config = self.engine.state.load_full().base_config.clone();
        self.sync_discovery_sources(&config).await
    }

    /// 把运行时配置的发现源全量同步到 Composite。
    ///
    /// 调用方必须持有 `state_mutex`；本方法再获取 `discovery_write_lock`，与增量
    /// 发现源批次共用同一串行域，旧批次无法删除新批次刚加入的源。
    pub(super) async fn sync_discovery_sources(&self, config: &RuntimeConfig) -> bool {
        let _discovery_guard = self.control.discovery_write_lock.lock().await;
        let composite = &self.control.discovery;
        {
            let last = self.control.last_synced_discovery.lock();
            if last
                .as_ref()
                .is_some_and(|prev| *prev == config.discovery_sources)
            {
                return true;
            }
        }
        let target_ids: HashSet<String> = config
            .discovery_sources
            .iter()
            .filter(|source| source.is_enabled())
            .map(|source| source.id().to_string())
            .collect();
        let current_ids: HashSet<String> = composite.client_ids().into_iter().collect();

        for id in current_ids.iter() {
            if !target_ids.contains(id.as_str()) {
                log::info!("发现源已停用或移除 [id={}]", id);
                composite.remove_client(id).await;
            }
        }

        let to_add: Vec<_> = config
            .discovery_sources
            .iter()
            .filter(|source| source.is_enabled())
            .cloned()
            .collect();
        let mut all_succeeded = true;
        if !to_add.is_empty() {
            let mut set = tokio::task::JoinSet::new();
            for source in to_add {
                let shutdown = self.shutdown_token();
                set.spawn(async move {
                    let id = source.id().to_string();
                    tokio::select! {
                        result = build_discovery_client_from_config(&source) => (id, result),
                        _ = shutdown.cancelled() => (
                            id,
                            Err(anyhow::anyhow!("收到停机信号，发现客户端构建已取消")),
                        ),
                    }
                });
            }
            while let Some(result) = set.join_next().await {
                match result {
                    Ok((id, Ok(client))) => {
                        let still_current = config
                            .discovery_sources
                            .iter()
                            .any(|source| source.id() == id && source.is_enabled());
                        if still_current {
                            log::info!("发现源已加入 [id={}]", id);
                            composite.add_client(client).await;
                        } else {
                            log::info!("发现源 [id={}] 已变更或停用，丢弃旧构建结果", id);
                        }
                    }
                    Ok((id, Err(error))) => {
                        log::error!("构造发现客户端失败 [id={:?}]: {:?}", id, error);
                        all_succeeded = false;
                    }
                    Err(error) => {
                        log::error!("发现源构建任务异步 join 失败: {:?}", error);
                        all_succeeded = false;
                    }
                }
            }
        }
        if all_succeeded {
            *self.control.last_synced_discovery.lock() = Some(config.discovery_sources.clone());
        } else {
            *self.control.last_synced_discovery.lock() = None;
        }
        all_succeeded
    }

    /// 应用发现源增删事件，返回本轮是否全部成功。
    pub(super) async fn apply_discovery_source_events(&self, discovery: &DiscoveryDiff) -> bool {
        let _discovery_guard = self.control.discovery_write_lock.lock().await;
        let composite = self.control.discovery.clone();
        let current_config = self.engine.state.load_full().base_config.clone();
        let mut any_failed = false;

        for id in &discovery.deleted {
            let still_configured = current_config
                .discovery_sources
                .iter()
                .any(|source| source.id() == id);
            if still_configured {
                log::info!("发现源 [id={}] 已被更新批次恢复，忽略旧删除事件", id);
                continue;
            }
            let removed = composite.remove_client(id).await;
            log::info!("发现源已删除 [id={}, removed={}]", id, removed);
        }

        if !discovery.upserted.is_empty() {
            let mut join_set = tokio::task::JoinSet::new();
            let shutdown = self.shutdown_token();
            for source in &discovery.upserted {
                let source = source.clone();
                let id = source.id().to_string();
                let child_shutdown = shutdown.clone();
                join_set.spawn(async move {
                    tokio::select! {
                        result = build_discovery_client_from_config(&source) => (id, source, result),
                        _ = child_shutdown.cancelled() => (
                            id,
                            source,
                            Err(anyhow::anyhow!("收到停机信号，发现客户端构建已取消")),
                        ),
                    }
                });
            }

            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((id, source, Ok(client))) => {
                        match self
                            .engine
                            .state
                            .load_full()
                            .base_config
                            .discovery_sources
                            .iter()
                            .find(|current| current.id() == id)
                        {
                            Some(current) if current == &source => {
                                log::info!("发现源已新增/更新 [id={}]", id);
                                composite.add_client(client).await;
                            }
                            Some(_) => log::info!(
                                "发现源 [id={}] 在构建期间已被更新，已忽略旧版本构建",
                                id
                            ),
                            None => {
                                log::info!("发现源 [id={}] 在构建期间已被移除，已忽略该变更", id)
                            }
                        }
                    }
                    Ok((id, _, Err(error))) => {
                        any_failed = true;
                        log::error!("构造发现客户端失败 [id={:?}]: {:?}", id, error);
                    }
                    Err(error) => {
                        any_failed = true;
                        log::error!("发现客户端构建任务异常退出: {:?}", error);
                    }
                }
            }
        }

        if any_failed {
            *self.control.last_synced_discovery.lock() = None;
            false
        } else {
            let discovery_sources = self
                .engine
                .state
                .load_full()
                .base_config
                .discovery_sources
                .clone();
            *self.control.last_synced_discovery.lock() = Some(discovery_sources);
            true
        }
    }

    /// 全量替换服务发现衍生的服务名集合。
    pub async fn replace_discovered_services(&self, services: HashSet<String>) -> bool {
        let _guard = self.control.state_mutex.lock().await;
        let valid_services = validate_discovered_services(services);
        let prev = self.engine.state.load_full();
        let base = prev.base_config.clone();
        let base_routes_count = base.routes.len();
        let global_timeouts = prev.global_timeouts.clone();
        let global_plugin_chain = prev.global_plugin_chain.clone();
        let lb_registry = self.engine.lb_registry.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let dynamic_routes = build_dynamic_routes(
                &base,
                &valid_services,
                &global_plugin_chain,
                &global_timeouts,
                &lb_registry,
            );
            (valid_services, dynamic_routes)
        })
        .await;
        let (valid_services, dynamic_routes) = match build_result {
            Ok(result) => result,
            Err(error) => {
                let error = anyhow::anyhow!("服务发现动态路由重建任务 join 失败: {error}");
                self.handle_rebuild_failure("服务发现路由", &error);
                return false;
            }
        };
        let discovered_count = valid_services.len();
        let mut next_state = (*prev).clone();
        next_state.dynamic_routes = Arc::new(dynamic_routes);
        let new_state = Arc::new(next_state);
        let merged_count = new_state.route_registry.route_count() + new_state.dynamic_routes.len();

        self.control
            .discovered_services
            .store(Arc::new(valid_services));
        self.engine.state.store(new_state.clone());
        let active_services = collect_active_lb_services(
            &new_state.route_registry,
            &self.control.discovered_services.load(),
        );
        self.engine.lb_registry.gc_unused(&active_services);

        drop(_guard);
        self.handle_rebuild_success(merged_count, base_routes_count, discovered_count);
        true
    }
}

/// 将外部发现结果收敛为已校验服务名，非法值只告警并跳过，不进入路由构建。
fn validate_discovered_services(services: HashSet<String>) -> HashSet<ServiceName> {
    let mut valid = HashSet::with_capacity(services.len());
    for service in services {
        match ServiceName::try_new(&service) {
            Ok(service_name) => {
                valid.insert(service_name);
            }
            Err(error) => {
                log::warn!(
                    "服务发现返回非法服务名 [{}]，已跳过动态路由生成: {}",
                    service,
                    error
                );
            }
        }
    }
    valid
}
