use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use arc_swap::ArcSwap;
use parking_lot::RwLock;
use tokio_util::sync::CancellationToken;

use galax_common::{DiscoveryConfig, TimeoutConfig};
use galax_config::{ConfigEvent, DynamicConfig};
use galax_discovery::build_discovery_client_from_config;
use galax_lb::LoadBalancerRegistry;
use galax_router::RouteRegistry;

use crate::proxy::timeout::GlobalTimeouts;

mod builder;
mod mcp;

#[cfg(test)]
mod tests;

pub use builder::{PluginCache, PluginChain, build_plugin_cache, collect_active_plugin_keys};
pub use mcp::run_mcp_refresh_loop;

pub(crate) use builder::{
    PluginInstanceCache, PrefetchedOpenapi, SelectiveRebuildParams, try_build_state,
    try_rebuild_state_selective,
};
pub(crate) use mcp::prefetch_mcp_openapi;

/// MCP 路由的统一 id:所有 mcp_services 共享一条 catch-all 路由。
pub(crate) const MCP_ROUTE_ID: &str = "__mcp_servers__";

/// 网关运行期核心状态，保证路由树与插件执行链更新的绝对原子一致性
pub struct GatewayState {
    pub route_registry: Arc<RouteRegistry>,
    pub plugin_cache: Arc<PluginCache>,
    pub tls_cert_manager: Arc<crate::tls::TlsCertificateManager>,
    pub mcp_registry: Arc<galax_mcp::McpRegistry>,
    /// 预计算的 MCP 自定义路径表(含 base_path 派生端点路径)，供端点匹配复用：
    /// 构建期一次算好，请求匹配零分配，避免每请求克隆全部 MCP 服务并
    /// format! 拼接派生路径。热更新时仅 `need_mcp` 重建，否则与
    /// `mcp_registry` 一并复用旧快照，保证 custom_paths 与 mcp_registry
    /// 永远取自同一状态快照。
    pub mcp_custom_paths: Arc<Vec<galax_mcp::McpCustomPath>>,
    /// MCP 服务统一前缀(与 mcp_registry 同快照原子更新,避免与 base_config 撕裂)
    pub mcp_path_prefix: String,
    /// MCP SSE endpoint 事件格式(与 mcp_registry 同快照原子更新)
    pub mcp_sse_endpoint_mode: galax_common::SseEndpointMode,
}

/// 网关运行时。
#[derive(Clone)]
pub struct Gateway {
    /// 路由匹配 + 插件缓存的原子状态实体(热路径读)
    pub state: Arc<ArcSwap<GatewayState>>,

    /// 负载均衡器注册表(管理所有微服务的懒加载 LB)
    pub lb_registry: Arc<LoadBalancerRegistry>,

    /// MCP SSE 会话注册表
    pub session_registry: Arc<galax_mcp::SessionRegistry>,

    /// 当前生效的动态配置基线
    pub(crate) base_config: Arc<ArcSwap<DynamicConfig>>,

    /// 服务发现衍生的服务名集合
    discovered_services: Arc<ArcSwap<HashSet<String>>>,

    /// 上次全量同步发现源时的配置快照(内容级 diff 用)。
    /// 同 id 发现源的实例/元数据变更必须触发重建;但配置快照未变化时
    /// (如 MySQL 源下仅改路由触发的 FullReload)应跳过,避免频繁重建
    /// Nacos 等重客户端。Arc 包裹以维持 Gateway 的 Clone derive。
    last_synced_discovery: Arc<parking_lot::Mutex<Option<Vec<DiscoveryConfig>>>>,

    /// 串行化 (base_config, discovered_services, state) 的「读-建-写」临界区:
    /// 配置热更新(apply_dynamic / apply_config_events)与服务发现变更
    /// (replace_discovered_services) 必须互斥,否则交错执行会产生丢失更新,
    /// state 永久停留在旧配置与旧发现的组合上且无任何告警。
    pub(crate) state_mutex: Arc<tokio::sync::Mutex<()>>,

    /// 重建失败的累计次数
    rebuild_fail_count: Arc<AtomicU64>,

    /// 全局上游超时基线(connect/read/write/idle + TCP keepalive)
    pub(crate) global_timeouts: GlobalTimeouts,

    /// 网关就绪标志
    ready: Arc<AtomicBool>,

    /// 动态配置
    pub config_store: Arc<RwLock<Option<Arc<dyn galax_config::ConfigStore>>>>,

    /// 配置仓库就绪通知
    pub config_store_notify: Arc<tokio::sync::Notify>,

    /// 静态配置的默认证书路径 (cert_path, key_path)
    default_cert_paths: Option<(String, String)>,

    /// Direct 路由域名解析并发 TTL 缓存(host:port → 解析结果)。
    /// 基于 mini_moka 并发缓存: 各域名独立并发写入(彻底杜绝快照覆盖丢失更新)、
    /// TinyLFU 驱逐策略淘汰冷条目, 正负缓存自动过期。见 peer.rs。
    pub(crate) dns_cache: mini_moka::sync::Cache<String, crate::proxy::peer::DnsCacheEntry>,

    /// MCP 远程 OpenAPI 预取缓存:(mcp_services 配置指纹 → 预取结果)。
    /// `replace_discovered_services` 随发现变更(5s 轮询)高频触发,旧实现
    /// 每次都并发重拉全部远程规范(单源 30s 超时,反复打被拉取方 spec 服务
    /// 器);MCP 配置未变时复用上次预取结果,变化才重新拉取。
    /// Arc 包裹以维持 Gateway 的 Clone derive(与 last_synced_discovery 一致);
    /// guard 不得跨 await(parking_lot guard 非 Send,见调用处)。
    pub(crate) mcp_prefetch_cache: Arc<parking_lot::Mutex<Option<builder::McpPrefetchEntry>>>,

    /// 实例级插件缓存(按 scope:name:args 复用限流器/熔断器等有状态插件实例，
    /// 隔离于单个 Gateway 实例，避免多网关并发时互相误清)。
    pub(crate) plugin_instance_cache: PluginInstanceCache,

    /// 全局根停机取消令牌，统一驱动长连接与后台任务优雅退场。
    pub(crate) shutdown: CancellationToken,
}

impl Gateway {
    /// 创建一个新的网关实例。
    pub fn new(
        lb_registry: Arc<LoadBalancerRegistry>,
        initial_config: DynamicConfig,
        timeout_config: TimeoutConfig,
        default_cert_paths: Option<(String, String)>,
    ) -> Result<Self> {
        let global_timeouts = GlobalTimeouts::from_config(&timeout_config);

        let default_paths = default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()));
        let plugin_instance_cache = PluginInstanceCache::new();
        // 初始构建无锁外预取(启动阶段,无并发更新),空表走现场拉取路径
        let (state, route_count) = try_build_state(
            &initial_config,
            &HashSet::new(),
            default_paths,
            &PrefetchedOpenapi::new(),
            &plugin_instance_cache,
        )?;

        crate::metrics::ROUTES_COUNT.set(route_count as i64);

        let dns_cache = mini_moka::sync::Cache::builder()
            .max_capacity(1024)
            .time_to_live(Duration::from_secs(30))
            .build();

        let gw = Self {
            state: Arc::new(ArcSwap::new(Arc::new(state))),
            lb_registry,
            session_registry: Arc::new(galax_mcp::SessionRegistry::new()),
            base_config: Arc::new(ArcSwap::new(Arc::new(initial_config))),
            discovered_services: Arc::new(ArcSwap::new(Arc::new(HashSet::new()))),
            last_synced_discovery: Arc::new(parking_lot::Mutex::new(None)),
            state_mutex: Arc::new(tokio::sync::Mutex::new(())),
            rebuild_fail_count: Arc::new(AtomicU64::new(0)),
            global_timeouts,
            ready: Arc::new(AtomicBool::new(false)),
            config_store: Arc::new(RwLock::new(None)),
            config_store_notify: Arc::new(tokio::sync::Notify::new()),
            default_cert_paths,
            dns_cache,
            mcp_prefetch_cache: Arc::new(parking_lot::Mutex::new(None)),
            plugin_instance_cache,
            shutdown: CancellationToken::new(),
        };

        Ok(gw)
    }

    /// 获取网关根停机取消令牌的克隆句柄。
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// 触发全网关优雅停机（取消根停机令牌并清理 SSE 会话）。
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.session_registry.shutdown();
    }

    /// 更新单个 MCP 服务的工具列表并重建 state
    /// 更新 MCP 服务的工具表,返回是否真正生效。
    ///
    /// 返回 `false` 表示本轮被跳过(拿不到 state_mutex)或服务已不存在——
    /// 调用方(MCP 刷新任务)据此**不记录完成时间戳**,让下轮 tick 立即重试;
    /// 若调用方无条件记录,被跳过的更新要等满整个 refresh_interval 才重试。
    pub fn update_mcp_service_tools(
        &self,
        service_id: &str,
        pairs: Vec<galax_mcp::openapi::ParsedToolPair>,
    ) -> bool {
        // 同步上下文无法 await state_mutex:拿不到锁(配置热更新/发现变更进行中)时
        // 跳过本轮更新,由 MCP 刷新任务下轮(5s)重试,避免 rcu 与 store 互相覆盖。
        let Ok(_guard) = self.state_mutex.try_lock() else {
            log::warn!(
                "MCP 服务 [{}] 工具表更新被跳过:网关状态更新进行中",
                service_id
            );
            return false;
        };
        let mut updated = false;
        self.state.rcu(|current| {
            let mut new_services = current.mcp_registry.services_map().clone();
            if let Some(runtime) = new_services.get(service_id) {
                let mut new_runtime = (**runtime).clone();
                new_runtime.update_tools(pairs.clone());
                new_services.insert(service_id.to_string(), Arc::new(new_runtime));
                let new_registry = galax_mcp::McpRegistry::new_from_map(new_services);
                updated = true;
                Arc::new(GatewayState {
                    route_registry: current.route_registry.clone(),
                    plugin_cache: current.plugin_cache.clone(),
                    tls_cert_manager: current.tls_cert_manager.clone(),
                    mcp_registry: Arc::new(new_registry),
                    mcp_custom_paths: current.mcp_custom_paths.clone(),
                    mcp_path_prefix: current.mcp_path_prefix.clone(),
                    mcp_sse_endpoint_mode: current.mcp_sse_endpoint_mode,
                })
            } else {
                current.clone()
            }
        });
        updated
    }

    /// 应用动态配置 (全量重构)。
    ///
    /// 返回 `Ok(())` 表示 state 已切换;`Err` 表示构建失败、旧 state 保留
    /// (错误已由 `handle_rebuild_failure` 记录)。调用方须区分场景处置:
    /// 启动期初始 apply 失败应 fail-fast 退出进程,运行期失败仅告警保留旧配置。
    pub async fn apply_dynamic(&self, config: DynamicConfig) -> Result<()> {
        // 远程 OpenAPI 预取必须在持锁前完成:持锁期间的网络拉取(单源最长 30s)
        // 会让全部配置事件与发现更新在锁上排队(见 prefetch_mcp_openapi)。
        let prefetched = prefetch_mcp_openapi(&config).await;
        // 与 replace_discovered_services / apply_config_events 串行,防丢失更新竞态
        let _guard = self.state_mutex.lock().await;
        let discovered = self.discovered_services.load_full();
        let base_routes_count = config.routes.len();
        let config_arc = Arc::new(config);

        let new_policies: HashMap<String, String> = config_arc
            .services
            .iter()
            .map(|(k, v)| (k.clone(), v.lb_policy.clone()))
            .collect();
        let hc_configs: HashMap<String, Option<galax_config::dynamic::HealthCheckConfig>> =
            config_arc
                .services
                .iter()
                .map(|(k, v)| (k.clone(), v.health_check.clone()))
                .collect();

        let config_for_build = config_arc.clone();
        let default_paths_owned = self.default_cert_paths.clone();
        let discovered_for_build = discovered.clone();
        let instance_cache = self.plugin_instance_cache.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_build_state(
                &config_for_build,
                &discovered_for_build,
                default_paths,
                &prefetched,
                &instance_cache,
            )
        })
        .await;

        let (new_state, merged_count) = match build_result {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                self.handle_rebuild_failure("动态配置", &e);
                return Err(e);
            }
            Err(e) => {
                let err = anyhow::anyhow!("重建 state 任务 join 失败: {e}");
                self.handle_rebuild_failure("动态配置", &err);
                return Err(err);
            }
        };

        // 先更新 base_config 基线并完成 LB/发现源副作用收敛,最后再切换 state:
        // 若先切换 state,新路由会在一段窗口内打到实例尚未注入的 LB(503)。
        // 副作用在锁内执行,低频热更新场景下可接受。
        self.base_config.store(config_arc);
        self.lb_registry.apply_policies(new_policies).await;
        self.lb_registry
            .apply_health_check_configs(hc_configs)
            .await;
        self.sync_discovery_sources().await;
        self.state.store(Arc::new(new_state));

        // 读-建-写与副作用收敛完成,释放串行锁
        drop(_guard);

        self.handle_rebuild_success(merged_count, base_routes_count, discovered.len());
        Ok(())
    }

    /// 锁外调用方(启动期)使用的同步入口:先拿 `state_mutex` 再执行
    /// [`Self::sync_discovery_sources`]。
    ///
    /// 后者会被 `apply_dynamic`/`apply_config_events` 在持锁临界区内调用,
    /// 若锁外调用方直接调它,「读 base_config + 早退检查 + add/remove_client」
    /// 整段与配置热更新交错:外部调用读旧配置通过早退检查后,热更新已把源
    /// 移除,外部调用随后把已删除的源加回 composite——状态残留。统一走锁后
    /// 与临界区互斥,消除 check-then-act 竞态。
    pub async fn sync_discovery_sources_safe(&self) {
        let _guard = self.state_mutex.lock().await;
        self.sync_discovery_sources().await;
    }

    /// 把 `base_config` 的发现源全量同步到 Composite。
    ///
    /// 注意:本方法**不**获取 `state_mutex`,调用方必须是已持锁的临界区
    /// (`apply_dynamic`/`apply_config_events`)或经 [`Self::sync_discovery_sources_safe`]
    /// 的锁外入口,否则与配置热更新存在 check-then-act 竞态(见上)。
    pub async fn sync_discovery_sources(&self) {
        let Some(composite) = self.lb_registry.discovery_client() else {
            return;
        };
        let config = self.base_config.load_full();
        // 内容级快照 diff:发现源未变化(新增/删除/同 id 内容更新均视为变化)时
        // 直接跳过——MySQL 源对任意配置变更都广播 FullReload,若每次都重建
        // 全部发现客户端,仅改路由也会触发 Nacos 等重客户端频繁重连。
        {
            let last = self.last_synced_discovery.lock();
            if last
                .as_ref()
                .is_some_and(|prev| *prev == config.discovery_sources)
            {
                return;
            }
        }
        let target_ids: HashSet<String> = config
            .discovery_sources
            .iter()
            .filter(|s| s.is_enabled())
            .map(|s| s.id().to_string())
            .collect();
        let current_ids: HashSet<String> = composite.client_ids().into_iter().collect();

        for id in current_ids.iter() {
            if !target_ids.contains(id.as_str()) {
                log::info!("发现源已停用或移除 [id={}]", id);
                composite.remove_client(id).await;
            }
        }

        // 对已启用的 target 全量 upsert 而非按 id 去重:add_client 对同 id 视为更新
        // (dispose 旧客户端并重放订阅推送),同 id 源的实例/元数据变更必须
        // 重建才能生效——旧实现按 id 过滤掉已存在的源,同 id 更新永久丢失。
        let to_add: Vec<_> = config
            .discovery_sources
            .iter()
            .filter(|s| s.is_enabled())
            .cloned()
            .collect();
        let mut all_succeeded = true;
        if !to_add.is_empty() {
            let mut set = tokio::task::JoinSet::new();
            for src in to_add {
                set.spawn(async move {
                    let id = src.id().to_string();
                    match build_discovery_client_from_config(&src).await {
                        Ok(client) => (id, Ok(client)),
                        Err(e) => (id, Err(e)),
                    }
                });
            }
            while let Some(res) = set.join_next().await {
                match res {
                    Ok((id, Ok(client))) => {
                        log::info!("发现源已加入 [id={}]", id);
                        composite.add_client(client).await;
                    }
                    Ok((id, Err(e))) => {
                        log::error!("构造发现客户端失败 [id={:?}]: {:?}", id, e);
                        all_succeeded = false;
                    }
                    Err(e) => {
                        log::error!("发现源构建任务异步 join 失败: {:?}", e);
                        all_succeeded = false;
                    }
                }
            }
        }
        if all_succeeded {
            *self.last_synced_discovery.lock() = Some(config.discovery_sources.clone());
        } else {
            *self.last_synced_discovery.lock() = None;
        }
    }

    /// 按 [`ConfigEvent`] 细粒度增量应用配置变更
    pub async fn apply_config_events(&self, config: DynamicConfig, events: &[ConfigEvent]) {
        let need_mcp = events.iter().any(|e| {
            matches!(
                e,
                ConfigEvent::McpServiceUpserted(_)
                    | ConfigEvent::McpServiceDeleted(_)
                    | ConfigEvent::FullReload(_)
            )
        });
        // 需要重建 MCP 维度时才预取远程 OpenAPI,且必须在持锁前完成
        // (持锁拉取会让全部配置事件在锁上排队,见 prefetch_mcp_openapi)。
        let prefetched = if need_mcp {
            prefetch_mcp_openapi(&config).await
        } else {
            PrefetchedOpenapi::new()
        };
        // 与 replace_discovered_services / apply_dynamic 串行,防丢失更新竞态
        let _guard = self.state_mutex.lock().await;
        let discovered = self.discovered_services.load_full();
        let base_routes_count = config.routes.len();
        let config_arc = Arc::new(config);

        let need_route = events.iter().any(|e| {
            matches!(
                e,
                ConfigEvent::RouteCreated(_)
                    | ConfigEvent::RouteUpdated(_)
                    | ConfigEvent::RouteOrderChanged(_)
                    | ConfigEvent::RouteDeleted(_)
                    | ConfigEvent::GlobalPluginUpserted(_)
                    | ConfigEvent::GlobalPluginDeleted(_)
                    // 服务协议/TLS 变更会改变动态兜底路由的目标 uri(merge_routes
                    // 按 base.services 的 protocol/tls 生成 lb:// / lb:ws:// / lbs://),
                    // 若不重建,base_config 已更新而路由树停留在旧协议,运行期
                    // 行为与配置长期不一致(保存成功但转发不变)。
                    | ConfigEvent::ServiceUpserted(_, _)
                    | ConfigEvent::ServiceDeleted(_)
                    | ConfigEvent::McpServiceUpserted(_)
                    | ConfigEvent::McpServiceDeleted(_)
                    | ConfigEvent::FullReload(_)
            )
        });
        let need_tls = events.iter().any(|e| {
            matches!(
                e,
                ConfigEvent::CertificateUpserted(_)
                    | ConfigEvent::CertificateDeleted(_)
                    | ConfigEvent::DomainUpserted(_)
                    | ConfigEvent::DomainDeleted(_)
                    | ConfigEvent::FullReload(_)
            )
        });
        let need_lb = events.iter().any(|e| {
            matches!(
                e,
                ConfigEvent::ServiceUpserted(_, _)
                    | ConfigEvent::ServiceDeleted(_)
                    | ConfigEvent::FullReload(_)
            )
        });

        let new_policies: Option<HashMap<String, String>> = if need_lb {
            Some(
                config_arc
                    .services
                    .iter()
                    .map(|(k, v)| (k.clone(), v.lb_policy.clone()))
                    .collect(),
            )
        } else {
            None
        };
        let hc_configs: Option<HashMap<String, Option<galax_config::dynamic::HealthCheckConfig>>> =
            if need_lb {
                Some(
                    config_arc
                        .services
                        .iter()
                        .map(|(k, v)| (k.clone(), v.health_check.clone()))
                        .collect(),
                )
            } else {
                None
            };

        let prev = self.state.load_full();
        let config_for_build = config_arc.clone();
        let discovered_for_build = discovered.clone();
        let default_paths_owned = self.default_cert_paths.clone();
        let instance_cache = self.plugin_instance_cache.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_rebuild_state_selective(SelectiveRebuildParams {
                base: &config_for_build,
                discovered: &discovered_for_build,
                default_cert_paths: default_paths,
                prev: &prev,
                need_route,
                need_tls,
                need_mcp,
                prefetched: &prefetched,
                instance_cache: &instance_cache,
            })
        })
        .await;

        let new_state = match build_result {
            Ok(Ok(state)) => Arc::new(state),
            Ok(Err(e)) => {
                self.handle_rebuild_failure("动态配置(增量)", &e);
                return;
            }
            Err(e) => {
                self.handle_rebuild_failure(
                    "动态配置(增量)",
                    &anyhow::anyhow!("重建 state 任务 join 失败: {e}"),
                );
                return;
            }
        };

        let merged_count = new_state.route_registry.routes().len();

        // 先更新 base_config 基线并完成 LB/发现源副作用收敛,最后再切换 state,
        // 避免新路由短暂打到实例尚未注入的 LB(503)。
        self.base_config.store(config_arc.clone());
        if need_lb {
            if let Some(policies) = new_policies {
                self.lb_registry.apply_policies(policies).await;
            }
            if let Some(hc) = hc_configs {
                self.lb_registry.apply_health_check_configs(hc).await;
            }
        }
        // FullReload 退化场景需在 state.store 之前同步发现源，与 apply_dynamic 保持一致，
        // 杜绝新路由短暂打到未注册发现源的 LB 返回 503。
        if events
            .iter()
            .any(|e| matches!(e, ConfigEvent::FullReload(_)))
        {
            self.sync_discovery_sources().await;
        }
        self.state.store(new_state.clone());

        // 读-建-写与副作用收敛完成,释放串行锁
        drop(_guard);

        self.mark_ready();
        crate::metrics::ROUTES_COUNT.set(merged_count as i64);

        let mut dims: Vec<&str> = Vec::new();
        if need_route {
            dims.push("路由树+插件缓存");
        }
        if need_tls {
            dims.push("TLS证书管理器");
        }
        if need_mcp {
            dims.push("MCP注册表");
        }
        if need_lb {
            dims.push("LB策略+健康检查");
        }
        log::info!(
            "网关增量热更新:重建维度[{}],合并后路由总数 {} (base 显式 {} 条, 自动发现服务 {} 个)",
            dims.join(","),
            merged_count,
            base_routes_count,
            discovered.len(),
        );

        if need_route {
            let active_keys =
                collect_active_plugin_keys(&config_arc.global_plugins, &new_state.route_registry);
            self.plugin_instance_cache.cleanup_orphans(&active_keys);
        }

        self.apply_discovery_source_events(events).await;
    }

    /// 应用 `DiscoverySource*` 事件:异步构建新增/更新的发现客户端并注入 Composite,
    /// 同步移除已删除的发现源。
    ///
    /// 构建在独立 task 中进行,完成后校验 base_config 版本,防止"构建期间配置已变"
    /// 导致过期客户端被注入。删除走 `remove_client` 的 await 路径(含 dispose)。
    async fn apply_discovery_source_events(&self, events: &[ConfigEvent]) {
        let mut had_discovery_event = false;
        for event in events {
            match event {
                ConfigEvent::DiscoverySourceUpserted(src) => {
                    had_discovery_event = true;
                    if let Some(composite) = self.lb_registry.discovery_client() {
                        let composite = composite.clone();
                        let src = src.clone();
                        let id = src.id().to_string();
                        let base_config = self.base_config.clone();
                        tokio::spawn(async move {
                            match build_discovery_client_from_config(&src).await {
                                Ok(client) => {
                                    match base_config
                                        .load_full()
                                        .discovery_sources
                                        .iter()
                                        .find(|s| s.id() == id)
                                    {
                                        Some(current) if current == &src => {
                                            log::info!("发现源已新增/更新 [id={}]", id);
                                            composite.add_client(client).await;
                                        }
                                        Some(_) => log::info!(
                                            "发现源 [id={}] 在构建期间已被更新，已忽略旧版本构建",
                                            id
                                        ),
                                        None => {
                                            log::info!(
                                                "发现源 [id={}] 在构建期间已被移除，已忽略该变更",
                                                id
                                            )
                                        }
                                    }
                                }
                                Err(e) => log::error!("构造发现客户端失败 [id={:?}]: {:?}", id, e),
                            }
                        });
                    }
                }
                ConfigEvent::DiscoverySourceDeleted(id) => {
                    had_discovery_event = true;
                    if let Some(composite) = self.lb_registry.discovery_client() {
                        let removed = composite.remove_client(id).await;
                        log::info!("发现源已删除 [id={}, removed={}]", id, removed);
                    }
                }
                _ => {}
            }
        }
        // 同步更新 last_synced_discovery 快照，防止后续 FullReload 对发现源 diff 产生误判
        if had_discovery_event {
            *self.last_synced_discovery.lock() =
                Some(self.base_config.load().discovery_sources.clone());
        }
    }

    /// 全量替换服务发现衍生的服务名集合。
    ///
    /// 与 apply_dynamic / apply_config_events 通过 [`Self::state_mutex`] 串行,
    /// 保证 (base_config, discovered_services, state) 三者始终出自同一份快照;
    /// 路由树构建在 `spawn_blocking` 中执行,避免阻塞 Pingora runtime worker 线程。
    ///
    /// 返回是否成功替换:构建失败(配置态证书/插件错误、发现服务名含 matchit
    /// 非法字符等)时保留旧 state 并返回 `false`,调用方(动态路由轮询)据此
    /// **不更新**其去重基线——服务集不变也能在下轮重试自愈;无条件更新基线
    /// 会让失败条件在服务集不变的情况下永远不再重试。
    pub async fn replace_discovered_services(&self, services: HashSet<String>) -> bool {
        // 远程 OpenAPI 预取须在持锁前完成:发现变更频繁(每次实例推送),
        // 持锁拉取会让配置事件与后续发现更新全部排队(见 prefetch_mcp_openapi)。
        // mcp_services 配置指纹不变时复用上次预取结果:旧实现随每次发现变更
        // (5s 轮询)并发重拉全部远程规范,反复打被拉取方 spec 服务器。
        // 缓存读写与 await 分开:parking_lot guard 非 Send,跨 await 会破坏
        // 本 future 的 Send 性(见 start_service 的编译错误)。
        let mut base_for_prefetch = self.base_config.load_full();
        let mcp_fingerprint = base_for_prefetch.mcp_services.clone();
        let cached = {
            let cache = self.mcp_prefetch_cache.lock();
            match &*cache {
                Some((prev_fp, prev)) if *prev_fp == mcp_fingerprint => Some(prev.clone()),
                _ => None,
            }
        };
        let mut prefetched = match cached {
            Some(p) => p,
            None => {
                let fresh = prefetch_mcp_openapi(&base_for_prefetch).await;
                self.mcp_prefetch_cache
                    .lock()
                    .replace((mcp_fingerprint, fresh.clone()));
                fresh
            }
        };

        // 冲突检测：若锁外预取期间 base_config 的 mcp_services 发生变更，立即释放锁后
        // 重新预取，避免持有 state_mutex 期间执行 30s 同步 OpenAPI 网络拉取。
        const MAX_PREFETCH_RETRIES: usize = 2;
        let (_guard, base) = {
            let mut attempt = 0usize;
            loop {
                let guard = self.state_mutex.lock().await;
                let current_base = self.base_config.load_full();
                let prefetch_snapshot: HashMap<&str, &galax_config::OpenapiConfig> =
                    base_for_prefetch
                        .mcp_services
                        .iter()
                        .map(|s| (s.id.as_str(), &s.openapi))
                        .collect();
                let stale = current_base
                    .mcp_services
                    .iter()
                    .filter(|svc| svc.enabled)
                    .any(|svc| match prefetch_snapshot.get(svc.id.as_str()) {
                        Some(prev) => *prev != &svc.openapi,
                        None => true,
                    });
                if !stale || attempt >= MAX_PREFETCH_RETRIES {
                    if stale {
                        log::warn!(
                            "MCP OpenAPI 配置在连续 {} 轮预取窗口内持续变化，回退按最新快照局部构建",
                            MAX_PREFETCH_RETRIES
                        );
                    }
                    break (guard, current_base);
                }
                attempt += 1;
                drop(guard);
                log::info!(
                    "检测到发现更新预取窗口期间 MCP 配置发生变更，释放锁并重新预取 OpenAPI (第 {attempt} 次)"
                );
                let fresh = prefetch_mcp_openapi(&current_base).await;
                let fp = current_base.mcp_services.clone();
                self.mcp_prefetch_cache.lock().replace((fp, fresh.clone()));
                base_for_prefetch = current_base;
                prefetched = fresh;
            }
        };
        drop(base_for_prefetch);
        let base_routes_count = base.routes.len();
        let discovered_count = services.len();

        let config_for_build = base;
        let services_for_build = services;
        let services_clone = services_for_build.clone();
        let default_paths_owned = self.default_cert_paths.clone();
        let instance_cache = self.plugin_instance_cache.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_build_state(
                &config_for_build,
                &services_clone,
                default_paths,
                &prefetched,
                &instance_cache,
            )
        })
        .await;

        let (new_state, merged_count) = match build_result {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                self.handle_rebuild_failure("服务发现变更", &e);
                return false;
            }
            Err(e) => {
                self.handle_rebuild_failure(
                    "服务发现变更",
                    &anyhow::anyhow!("重建 state 任务 join 失败: {e}"),
                );
                return false;
            }
        };

        self.discovered_services.store(Arc::new(services_for_build));
        self.state.store(Arc::new(new_state));

        // 三件套(读-建-写)完成,释放串行锁
        drop(_guard);

        self.handle_rebuild_success(merged_count, base_routes_count, discovered_count);
        true
    }

    fn handle_rebuild_failure(&self, context: &str, err: &anyhow::Error) {
        let prev = self.rebuild_fail_count.fetch_add(1, Ordering::Relaxed);
        crate::metrics::CONFIG_REBUILD_FAILURES.inc();
        log::error!(
            "应用{}失败:重建 RouteRegistry 失败,保留旧状态(累计失败 {} -> {}): {:?}",
            context,
            prev,
            prev + 1,
            err
        );
    }

    fn handle_rebuild_success(
        &self,
        merged_count: usize,
        base_routes_count: usize,
        discovered_count: usize,
    ) {
        self.mark_ready();
        crate::metrics::ROUTES_COUNT.set(merged_count as i64);
        {
            let state = self.state.load();
            let base = self.base_config.load();
            let active_keys =
                collect_active_plugin_keys(&base.global_plugins, &state.route_registry);
            self.plugin_instance_cache.cleanup_orphans(&active_keys);
        }
        log::info!(
            "配置热更新成功:路由总数 {}，base 显式 {} 条, 自动发现服务共 {} 个, 实际生成兜底路由 {} 条",
            merged_count,
            base_routes_count,
            discovered_count,
            merged_count.saturating_sub(base_routes_count)
        );
    }

    /// 读取 [`try_build_state`] 失败累计次数
    pub fn rebuild_fail_count(&self) -> u64 {
        self.rebuild_fail_count.load(Ordering::Relaxed)
    }

    /// 标记网关已就绪
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    /// 网关是否就绪
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    /// 当前生效路由总数
    pub fn route_count(&self) -> usize {
        self.state.load().route_registry.routes().len()
    }

    /// 注册当前生效的动态配置
    pub fn set_config_store(&self, store: Arc<dyn galax_config::ConfigStore>) {
        *self.config_store.write() = Some(store);
        self.config_store_notify.notify_waiters();
    }

    /// 获取当前生效的动态配置
    pub fn config_store(&self) -> Option<Arc<dyn galax_config::ConfigStore>> {
        self.config_store.read().clone()
    }
}
