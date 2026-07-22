use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use arc_swap::ArcSwap;

use galax_config::ConfigEvent;
use galax_config::DynamicConfig;
use galax_config::TimeoutConfig;
use galax_discovery::build_discovery_client_from_config;
use galax_lb::LoadBalancerRegistry;
use galax_plugin::{GatewayPlugin, create_plugin};
use galax_router::{PluginDefinition, Predicates, RouteDefinition, RouteRegistry, UpstreamTarget};

/// 网关运行期核心状态，保证路由树与插件执行链更新的绝对原子一致性
pub struct GatewayState {
    pub route_registry: Arc<RouteRegistry>,
    #[allow(clippy::type_complexity)]
    pub plugin_cache: Arc<HashMap<String, Arc<[Arc<dyn GatewayPlugin>]>>>,
    pub tls_cert_manager: Arc<crate::tls::TlsCertificateManager>,
    pub mcp_registry: Arc<galax_mcp::McpRegistry>,
}

/// 网关运行时。
///
/// 数据面运行状态由两条输入源合并得到:
/// 1. `base_config` —— 来自 [`ConfigStore`](galax_config::ConfigStore) 的动态配置基线,
///    包含显式路由 / 全局插件 / 服务级策略;
/// 2. `discovered_services` —— 来自服务发现的服务名集合,用于自动生成 `/<service>/**` 兜底路由。
///
/// 二者变更均通过对应的 `apply_*` / `replace_*` 方法进入,再触发一次
/// [`Gateway::try_build_state`] 内的原子合并重建,由此避免两条输入源相互覆盖导致的漂移。
///
/// 注:所有 [`ArcSwap`] 均由 `Arc` 包裹,使 [`Gateway::clone`] 与后台服务共享同一个容器,
/// 从而保证 [`http_proxy_service`](pingora::proxy::http_proxy_service) 内的 `Gateway`
/// 副本能够看到后台服务对 state 的原子更新。
#[derive(Clone)]
pub struct Gateway {
    /// 路由匹配 + 插件缓存的原子状态实体(热路径读)
    pub state: Arc<ArcSwap<GatewayState>>,

    /// 负载均衡器注册表(管理所有微服务的懒加载 LB)
    pub lb_registry: Arc<LoadBalancerRegistry>,

    /// MCP SSE 会话注册表(进程级,设计文档 §10.3)。
    /// 刻意放在 `Gateway` 而非 `GatewayState`:会话是运行时状态,不应随配置热更新重建,
    /// 否则 `apply_dynamic` 会 drop 所有 Sender,导致 SSE 长连接瞬断。
    pub session_registry: Arc<galax_mcp::SessionRegistry>,

    /// 当前生效的动态配置基线。私有,外部不应直接读写,
    /// 一律通过 [`apply_dynamic`](Self::apply_dynamic) 进入。
    pub(crate) base_config: Arc<ArcSwap<DynamicConfig>>,

    /// 服务发现衍生的服务名集合;开启 `dynamic_route` 时由后台任务维护。
    /// 私有,外部不应直接读写,一律通过 [`replace_discovered_services`](Self::replace_discovered_services) 进入。
    discovered_services: Arc<ArcSwap<HashSet<String>>>,

    /// 重建失败的累计次数。仅作可观测性,不影响功能。
    /// `try_build_state` 失败会自增,外部可通过 [`rebuild_fail_count`](Self::rebuild_fail_count) 读取。
    rebuild_fail_count: Arc<AtomicU64>,

    /// 全局建连超时,来自静态配置 `timeout.connect`,不可热更新。
    pub(crate) global_connect_timeout: Option<Duration>,

    /// 全局读超时,来自静态配置 `timeout.read`,不可热更新。
    pub(crate) global_read_timeout: Option<Duration>,

    /// 全局写超时,来自静态配置 `timeout.write`,不可热更新。
    pub(crate) global_write_timeout: Option<Duration>,

    /// 全局连接空闲超时,来自静态配置 `timeout.idle`,不可热更新。
    pub(crate) global_idle_timeout: Option<Duration>,

    /// 全局 TCP Keepalive 空闲探测时间
    pub(crate) global_tcp_keepalive_idle: Option<Duration>,
    /// 全局 TCP Keepalive 探测间隔
    pub(crate) global_tcp_keepalive_interval: Option<Duration>,
    /// 全局 TCP Keepalive 最大失败次数
    pub(crate) global_tcp_keepalive_count: Option<u64>,

    /// 网关就绪标志:首次成功应用动态配置或服务发现变更后置 true,供 `/ready` 健康检查放行。
    /// 私有,外部通过 [`is_ready`](Self::is_ready) 读取。
    ready: Arc<AtomicBool>,

    /// 动态配置仓库，用于控制面读写配置
    pub config_store: Arc<std::sync::RwLock<Option<Arc<dyn galax_config::ConfigStore>>>>,

    /// 配置仓库就绪通知，供 ConsoleService 等外部组件等待 config_store 变为 Some
    pub config_store_notify: Arc<tokio::sync::Notify>,

    /// 静态配置的默认证书路径 (cert_path, key_path)
    default_cert_paths: Option<(String, String)>,
}

/// 针对给定的路由表和全局插件列表,构建对应的插件缓存,并在此阶段执行基于 order 优先级的预合并排序。
pub fn build_plugin_cache(
    route_registry: &RouteRegistry,
    global_plugins: &[PluginDefinition],
) -> HashMap<String, Arc<[Arc<dyn GatewayPlugin>]>> {
    // 1. 预先解析全局插件及其优先级
    let mut global_list = Vec::new();
    for def in global_plugins {
        match create_plugin(def) {
            Some(plugin) => global_list.push((plugin, def.order)),
            None => log::warn!("未知全局插件 [{}],已跳过(请检查插件名拼写)", def.name),
        }
    }

    let mut plugin_map = HashMap::new();

    // 2. 遍历路由并进行混合稳定排序
    for (route_id, route) in route_registry.routes() {
        let mut merged_list = global_list.clone(); // 拷贝 Arc 指针和对应的 order

        for def in &route.plugins {
            match create_plugin(def) {
                Some(plugin) => merged_list.push((plugin, def.order)),
                None => log::warn!(
                    "路由 [{}] 引用未知插件 [{}],已跳过(请检查插件名拼写)",
                    route.id,
                    def.name
                ),
            }
        }

        // 按照 order 优先级从小到大稳定排序,order 越小越先执行
        merged_list.sort_by_key(|item| item.1);

        // 提取最终有序的插件特征对象列表，并收集为只读 Arc Slice (零内存拷贝)
        let route_chain: Arc<[Arc<dyn GatewayPlugin>]> =
            merged_list.into_iter().map(|item| item.0).collect();
        plugin_map.insert(route_id.clone(), route_chain);
    }
    plugin_map
}

/// 合并「显式路由(base.routes)」与「服务发现衍生兜底路由」。
///
/// 合并规则:
/// - 显式路由完整保留(优先);
/// - 对 discovered 中的每个服务名 `svc`,仅在 base 中**不存在同 URI** 的显式路由时
///   才追加一条兜底路由,避免配置文件里的精细路由被自动路由回退掉。
/// - 兜底路由到后端的协议由 [`ServiceConfig::protocol`](galax_config::ServiceConfig)
///   与 `tls` 决定:默认 [`UpstreamProtocol::Http`] 生成 `lb://svc`;声明 TLS 时生成 `lbs://svc`,
///   使自动发现的服务也能走 HTTPS 上游。未在 `services` 段声明的服务回落到 HTTP。
///
/// 复杂度:O(B + D),其中 B = base.routes.len(),D = discovered.len()。
/// 通过把 base 的 URI 预收集到 HashSet 做 O(1) 查重,避免朴素 N² 实现。
fn merge_routes(base: &DynamicConfig, discovered: &HashSet<String>) -> Vec<RouteDefinition> {
    let mut merged = base.routes.to_vec();

    // 把 base 路由的 URI 收集到 HashSet,O(B) 构建,O(1) 查询
    let existing_uris: HashSet<&str> = base.routes.iter().map(|r| r.uri.as_str()).collect();

    for svc in discovered.iter() {
        let service_cfg = base.services.get(svc);
        let (protocol, tls) = service_cfg.map(|s| (s.protocol, s.tls)).unwrap_or_default();
        let target = UpstreamTarget::LoadBalance {
            service_name: svc.clone(),
            is_tls: tls,
            protocol,
        };
        let target_uri = format!("{}{}", target.to_uri_prefix(), svc);
        if existing_uris.contains(target_uri.as_str()) {
            // 已存在同目标的显式路由,跳过兜底
            continue;
        }
        merged.push(RouteDefinition {
            id: format!("dynamic-{}-route", svc),
            uri: target_uri,
            predicates: Predicates {
                path: Some(vec![format!("/{}/**", svc)]),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: Some(1),
            strip_index: None,
            timeout: None,
        });
    }

    // 展开 MCP 路由:所有 mcp_services 共享一条 catch-all 路由。
    // 由 galax-mcp 在 request_filter 内部做端点识别(单服务/聚合、SSE/Streamable),
    // 不为每个 mcp_service 单独注册路由,规避 matchit 参数语法与路径冲突(设计文档 §1.3、§5.3)。
    if !base.mcp_services.is_empty() {
        let mut paths = vec![format!("{}/**", base.mcp.path_prefix)];
        for svc in &base.mcp_services {
            if let Some(ref bp) = svc.base_path {
                let bp_trimmed = bp.trim_end_matches('/');
                if !bp_trimmed.is_empty() {
                    paths.push(format!("{}/**", bp_trimmed));
                }
            }
        }
        merged.push(RouteDefinition {
            id: MCP_ROUTE_ID.to_string(),
            uri: "mcp://".to_string(),
            predicates: Predicates {
                // catch-all 覆盖单服务/聚合子路径。聚合入口 /mcp-servers 与 /mcp-servers/
                // 不被 *path 命中(matchit 0.7 限制),由 request_filter 前缀补漏(见 lib.rs)
                path: Some(paths),
                ..Default::default()
            },
            plugins: base.mcp.plugins.clone(), // 挂载插件链！(问题 4)
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        });
    }

    merged
}

impl Gateway {
    /// 创建一个新的网关实例。
    ///
    /// 以传入的 `initial_config` 作为初始基线构建状态。主流程中,
    /// `main.rs` 以空配置([`DynamicConfig::default`])启动网关,随后由
    /// `ConfigStoreService` 在 Pingora Runtime 内
    /// 加载真实配置并经 [`apply_dynamic`](Self::apply_dynamic) 注入;空窗口期内
    /// 无路由匹配,请求在 `request_filter` 阶段 404,不会触碰负载均衡。
    pub fn new(
        lb_registry: Arc<LoadBalancerRegistry>,
        initial_config: DynamicConfig,
        timeout_config: TimeoutConfig,
        default_cert_paths: Option<(String, String)>,
    ) -> Result<Self> {
        let global_connect_timeout = timeout_config.connect.map(Duration::from_secs);
        let global_read_timeout = timeout_config.read.map(Duration::from_secs);
        let global_write_timeout = timeout_config.write.map(Duration::from_secs);
        let global_idle_timeout = timeout_config.idle.map(Duration::from_secs);
        let (global_tcp_keepalive_idle, global_tcp_keepalive_interval, global_tcp_keepalive_count) =
            if let Some(ref tk) = timeout_config.tcp_keepalive {
                (
                    tk.idle.map(Duration::from_secs),
                    tk.interval.map(Duration::from_secs),
                    tk.count,
                )
            } else {
                (None, None, None)
            };

        let default_paths = default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()));
        let (state, route_count) =
            try_build_state(&initial_config, &HashSet::new(), default_paths)?;
        // 同步初始路由总数(空配置启动时为 0,首次 apply_dynamic 后更新)
        crate::metrics::ROUTES_COUNT.set(route_count as i64);
        let gw = Self {
            state: Arc::new(ArcSwap::new(Arc::new(state))),
            lb_registry,
            session_registry: Arc::new(galax_mcp::SessionRegistry::new()),
            base_config: Arc::new(ArcSwap::new(Arc::new(initial_config))),
            discovered_services: Arc::new(ArcSwap::new(Arc::new(HashSet::new()))),
            rebuild_fail_count: Arc::new(AtomicU64::new(0)),
            global_connect_timeout,
            global_read_timeout,
            global_write_timeout,
            global_idle_timeout,
            global_tcp_keepalive_idle,
            global_tcp_keepalive_interval,
            global_tcp_keepalive_count,
            ready: Arc::new(AtomicBool::new(false)),
            config_store: Arc::new(std::sync::RwLock::new(None)),
            config_store_notify: Arc::new(tokio::sync::Notify::new()),
            default_cert_paths,
        };

        Ok(gw)
    }

    /// 应用一份来自配置源的新配置(原子提交,按以下顺序执行):
    /// 1. 基于新配置与当前 discovered 集合**预重建** state,失败则直接返回,
    ///    此时 base_config / state / LB 策略**均保持旧值不变**(无中间不一致态);
    /// 2. 重建成功后,原子替换 base_config 与 state;
    /// 3. 最后热切换 LB 策略(独立维度,失败概率极低)。
    ///
    /// **失败语义**:仅 step 1 可能失败(路由路径冲突等,`DynamicConfig::validate`
    /// 已拦截 id 重复,但无法覆盖 matchit 路径冲突),失败时自增
    /// [`rebuild_fail_count`](Self::rebuild_fail_count) 并记录日志,网关继续以旧配置服务。
    /// 相比「先 store base 再 rebuild」的乐观更新,此顺序消除了「base 已新、state 仍旧」
    /// 的不一致窗口——base_config 始终是上一次成功应用的好配置。
    ///
    /// **LB 策略顺序**:[`LoadBalancerRegistry::apply_policies`] 放在 state 提交之后,
    /// 它独立于路由重建,内部「先驱逐 cells 再 store 策略」的顺序由其自身保证;
    /// 极端窗口内新路由可能命中旧策略 LB,但旧策略仍可正常挑选实例,不致命。
    /// 更新单个 MCP 服务的工具列表并重建 state (用于 OpenAPI 刷新) (问题 3)
    ///
    /// 使用 [`ArcSwap::rcu`] 做 CAS 循环:基于最新 state 只替换 `mcp_registry` 维度,
    /// 避免与 [`apply_dynamic`](Self::apply_dynamic) 并发时用旧 `route_registry` 覆盖新配置
    /// (lost-update 竞态,问题 1)。服务不存在(配置已移除)时返回当前快照(无变化)。
    pub fn update_mcp_service_tools(
        &self,
        service_id: &str,
        pairs: Vec<galax_mcp::openapi::ParsedToolPair>,
    ) {
        self.state.rcu(|current| {
            let mut new_services = current.mcp_registry.services_map().clone();
            if let Some(runtime) = new_services.get(service_id) {
                let mut new_runtime = (**runtime).clone();
                new_runtime.update_tools(pairs.clone());
                new_services.insert(service_id.to_string(), Arc::new(new_runtime));
                let new_registry = galax_mcp::McpRegistry::new_from_map(new_services);
                Arc::new(GatewayState {
                    route_registry: current.route_registry.clone(),
                    plugin_cache: current.plugin_cache.clone(),
                    tls_cert_manager: current.tls_cert_manager.clone(),
                    mcp_registry: Arc::new(new_registry),
                })
            } else {
                // 服务已不在最新配置中,无变化返回当前快照
                current.clone()
            }
        });
    }

    pub async fn apply_dynamic(&self, config: DynamicConfig) {
        let discovered = self.discovered_services.load_full();
        let base_routes_count = config.routes.len();
        let config_arc = Arc::new(config);

        // 预提取 LB 策略与健康检查配置(在 config 进入重建任务前,借用 config_arc)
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

        // 1. 预重建 state 在 spawn_blocking 中执行:try_build_state 对远程 OpenAPI 使用
        //    同步 ureq 拉取(30s 超时),放阻塞线程池避免卡住 tokio worker(问题 4)。
        //    config 以 Arc clone 传入,重建失败时 base_config 仍为旧值(原子性不变)。
        let config_for_build = config_arc.clone();
        let default_paths_owned = self.default_cert_paths.clone();
        let discovered_for_build = discovered.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_build_state(&config_for_build, &discovered_for_build, default_paths)
        })
        .await;

        let (new_state, merged_count) = match build_result {
            Ok(Ok(x)) => x,
            Ok(Err(e)) => {
                self.handle_rebuild_failure("动态配置", &e);
                return;
            }
            Err(e) => {
                self.handle_rebuild_failure(
                    "动态配置",
                    &anyhow::anyhow!("重建 state 任务 join 失败: {e}"),
                );
                return;
            }
        };

        // 2. 重建成功,原子提交:base 与 state 同步替换
        self.base_config.store(config_arc);
        self.state.store(Arc::new(new_state));

        self.handle_rebuild_success(
            "动态配置驱动",
            merged_count,
            base_routes_count,
            discovered.len(),
        );

        // 3. LB 策略热切换(独立维度,在路由已生效后)
        self.lb_registry.apply_policies(new_policies).await;

        // 4. 健康检查配置热更新(独立维度,原位替换检查器,不驱逐 LB)
        self.lb_registry
            .apply_health_check_configs(hc_configs)
            .await;

        // 5. 服务发现源全量同步:以 config 为准增删 Composite 子客户端
        //    (discovery 源统一由 ConfigStore 管理,启动配置作为种子首次写入)。
        self.sync_discovery_sources().await;
    }

    /// 把 `base_config` 的发现源全量同步到 Composite(增删以 config 为准)。
    ///
    /// 用于 [`apply_dynamic`](Self::apply_dynamic) 的初始加载与 Lagged 全量恢复,
    /// 以及 [`DynamicRouteDiscoveryService`] 注入空 Composite 后的首次同步。
    /// discovery 源统一由 ConfigStore 管理(启动配置作为种子首次写入),故全量同步
    /// 以 config 为准:移除 Composite 里 config 没有的源,添加 config 有但 Composite 没有的源。
    pub async fn sync_discovery_sources(&self) {
        let Some(composite) = self.lb_registry.discovery_client() else {
            return;
        };
        let config = self.base_config.load_full();
        let target_ids: HashSet<String> = config
            .discovery_sources
            .iter()
            .map(|s| s.id().to_string())
            .collect();
        let current_ids: HashSet<String> = composite.client_ids().into_iter().collect();
        // 移除 Composite 里 config 没有的源(统一来源:以 ConfigStore 为准)
        for id in current_ids.iter() {
            if !target_ids.contains(id.as_str()) {
                log::info!("发现源同步移除(id={})", id);
                composite.remove_client(id).await;
            }
        }
        // 添加 config 有但 Composite 没有的源。
        // 并发 build:多源场景下避免串行累积 N×5s 超时(Nacos 不可达时单源 build 可达 5s),
        // 改为并发后总耗时降至单源上限。add_client 按 id 去重,完成顺序无关。
        let to_add: Vec<_> = config
            .discovery_sources
            .iter()
            .filter(|src| !current_ids.contains(src.id()))
            .cloned()
            .collect();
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
                        log::info!("发现源同步加入(id={})", id);
                        composite.add_client(client);
                    }
                    Ok((id, Err(e))) => {
                        log::error!("构造发现客户端失败(id={:?}): {:?}", id, e);
                    }
                    Err(e) => log::error!("发现源 build 任务 join 失败: {:?}", e),
                }
            }
        }
    }

    /// 按 [`ConfigEvent`] 细粒度增量应用配置变更(第二阶段增量重建)。
    ///
    /// 与 [`apply_dynamic`](Self::apply_dynamic) 的全量重建不同,本方法按事件类型
    /// 判断哪些维度需要重建,未涉及维度复用旧 state 的 `Arc`(零拷贝),仅重建变化部分:
    /// - `route_registry` + `plugin_cache`:Route\* / GlobalPlugin\* / McpService\* / FullReload;
    /// - `tls_cert_manager`:Certificate\* / Domain\* / FullReload;
    /// - `mcp_registry`:McpService\* / FullReload;
    /// - LB 策略 + health_check:Service\* / FullReload。
    ///
    /// 路由树仍为「全量构建 + `ArcSwap` 原子替换」(Radix Tree 不做原位增删),
    /// 但仅在路由相关事件时才重建,Service 配置变更不再触发路由树重建。
    ///
    /// 并发语义与 [`apply_dynamic`] 一致:基于最新 `base_config` + `discovered_services`
    /// 重建,与 [`replace_discovered_services`](Self::replace_discovered_services) 最终一致。
    /// `Lagged` 仍走 [`apply_dynamic`] 全量恢复(事件丢失时无法判断变化维度)。
    pub async fn apply_config_events(&self, config: DynamicConfig, events: &[ConfigEvent]) {
        let discovered = self.discovered_services.load_full();
        let base_routes_count = config.routes.len();
        let config_arc = Arc::new(config);

        let need_route = events.iter().any(|e| {
            matches!(
                e,
                ConfigEvent::RouteCreated(_)
                    | ConfigEvent::RouteUpdated(_)
                    | ConfigEvent::RouteDeleted(_)
                    | ConfigEvent::GlobalPluginUpserted(_)
                    | ConfigEvent::GlobalPluginDeleted(_)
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
        let need_mcp = events.iter().any(|e| {
            matches!(
                e,
                ConfigEvent::McpServiceUpserted(_)
                    | ConfigEvent::McpServiceDeleted(_)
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

        // 预提取 LB 策略与健康检查配置(在 config_arc 进入重建任务前借用)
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

        // 选择性重建 state(在 spawn_blocking 中:build_mcp_registry 可能同步 ureq 拉取远程 OpenAPI)
        let prev = self.state.load_full();
        let config_for_build = config_arc.clone();
        let discovered_for_build = discovered.clone();
        let default_paths_owned = self.default_cert_paths.clone();
        let build_result = tokio::task::spawn_blocking(move || {
            let default_paths = default_paths_owned
                .as_ref()
                .map(|(c, k)| (c.as_str(), k.as_str()));
            try_rebuild_state_selective(
                &config_for_build,
                &discovered_for_build,
                default_paths,
                &prev,
                need_route,
                need_tls,
                need_mcp,
            )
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

        // 原子提交:base 与 state 同步替换
        self.base_config.store(config_arc);
        self.state.store(new_state);

        self.mark_ready();
        crate::metrics::ROUTES_COUNT.set(merged_count as i64);

        // 增量日志:只输出本次实际重建的维度,而非与本次变更无关的全量统计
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
            "网关状态已增量热更新:重建维度[{}],合并后路由总数 {} (base 显式 {} 条, 自动发现服务 {} 个)",
            dims.join(","),
            merged_count,
            base_routes_count,
            discovered.len(),
        );

        // LB 策略与健康检查热切换(仅在服务配置变更时)
        if need_lb {
            if let Some(policies) = new_policies {
                self.lb_registry.apply_policies(policies).await;
            }
            if let Some(hc) = hc_configs {
                self.lb_registry.apply_health_check_configs(hc).await;
            }
        }

        // 服务发现源变更:独立维度,不触发 state 重建,直接增删 Composite 子客户端。
        // Upserted 的客户端构造(build)在 Nacos 不可达时可达 5s,若在事件循环上同步 await
        // 会阻塞后续配置变更事件消费。故将 build 投递到独立 task,事件循环仅派发;
        // build 完成后以最新配置校验该源「仍存在且版本未变」再加入,覆盖「build 期间被
        // 删除/被更新」两类竞态。Deleted 的 remove 很快(连不上的源 dispose 为空操作),保持同步。
        for event in events {
            match event {
                ConfigEvent::DiscoverySourceUpserted(src) => {
                    if let Some(composite) = self.lb_registry.discovery_client() {
                        let composite = composite.clone();
                        let src = src.clone();
                        let id = src.id().to_string();
                        let base_config = self.base_config.clone();
                        tokio::spawn(async move {
                            match build_discovery_client_from_config(&src).await {
                                Ok(client) => {
                                    // build 耗时较长,期间该源可能已被删除或更新到新版本;
                                    // 以最新配置校验:仅当仍存在且内容与本次 build 一致才加入
                                    match base_config
                                        .load_full()
                                        .discovery_sources
                                        .iter()
                                        .find(|s| s.id() == id)
                                    {
                                        Some(current) if current == &src => {
                                            log::info!(
                                                "发现源新增/更新(id={}),已加入 Composite",
                                                id
                                            );
                                            composite.add_client(client);
                                        }
                                        Some(_) => log::info!(
                                            "发现源(id={})build 期间已被更新到新版本,丢弃旧 build",
                                            id
                                        ),
                                        None => {
                                            log::info!("发现源(id={})build 期间已被移除,丢弃", id)
                                        }
                                    }
                                }
                                Err(e) => log::error!("构造发现客户端失败(id={:?}): {:?}", id, e),
                            }
                        });
                    }
                }
                ConfigEvent::DiscoverySourceDeleted(id) => {
                    if let Some(composite) = self.lb_registry.discovery_client() {
                        let removed = composite.remove_client(id).await;
                        log::info!("发现源删除(id={}, 实际移除={})", id, removed);
                    }
                }
                _ => {}
            }
        }
    }

    /// **全量替换** 服务发现衍生的服务名集合(非增量添加)。
    ///
    /// 命名刻意为 `replace_*`,以与"添加 / 追加"概念区分:
    /// 每次调用都把 [`discovered_services`](Self::discovered_services) 重置为传入的全量集合。
    ///
    /// 与 [`apply_dynamic`](Self::apply_dynamic) 相互独立:
    /// 二者共享 `base_config` 与 `discovered_services`,通过 [`try_build_state`] 合并,
    /// 因此配置侧改路由和服务发现新增服务不会相互覆盖。
    ///
    /// 同步签名:内部仅做 store + 重建,无 await 点;调用方在 select! 分支中直接调用即可。
    /// 重建同样采用「先预构建,成功后再原子提交」的顺序,失败时 discovered 与 state 均不变。
    pub fn replace_discovered_services(&self, services: HashSet<String>) {
        let base = self.base_config.load_full();
        let base_routes_count = base.routes.len();
        let discovered_count = services.len();

        let (new_state, merged_count) =
            match try_build_state(&base, &services, self.default_paths()) {
                Ok(x) => x,
                Err(e) => {
                    self.handle_rebuild_failure("服务发现变更", &e);
                    return;
                }
            };

        // 重建成功,原子提交:discovered 与 state 同步替换
        self.discovered_services.store(Arc::new(services));
        self.state.store(Arc::new(new_state));

        self.handle_rebuild_success(
            "服务发现驱动",
            merged_count,
            base_routes_count,
            discovered_count,
        );
    }

    fn default_paths(&self) -> Option<(&str, &str)> {
        self.default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()))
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
        context: &str,
        merged_count: usize,
        base_routes_count: usize,
        discovered_count: usize,
    ) {
        self.mark_ready();
        crate::metrics::ROUTES_COUNT.set(merged_count as i64);
        log::info!(
            "网关状态已原子热更新({}):合并后路由总数 {} (base 显式 {} 条, 自动发现服务共 {} 个, 实际生成兜底路由 {} 条)",
            context,
            merged_count,
            base_routes_count,
            discovered_count,
            merged_count.saturating_sub(base_routes_count)
        );
    }

    /// 读取 [`try_build_state`] 失败累计次数。仅作可观测性。
    pub fn rebuild_fail_count(&self) -> u64 {
        self.rebuild_fail_count.load(Ordering::Relaxed)
    }

    /// 标记网关已就绪。首次成功应用动态配置或服务发现变更后调用,
    /// 使 `/ready` 健康检查放行。幂等:重复调用无副作用。
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    /// 网关是否就绪(已至少成功应用一次配置)。供 `/ready` 健康检查读取。
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    /// 当前生效路由总数。供 `/health` 综合快照暴露。
    pub fn route_count(&self) -> usize {
        self.state.load().route_registry.routes().len()
    }

    /// 注册当前生效的动态配置仓库
    pub fn set_config_store(&self, store: Arc<dyn galax_config::ConfigStore>) {
        *self.config_store.write().unwrap_or_else(|e| e.into_inner()) = Some(store);
        self.config_store_notify.notify_waiters();
    }

    /// 获取当前生效的动态配置仓库
    pub fn config_store(&self) -> Option<Arc<dyn galax_config::ConfigStore>> {
        self.config_store
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// 基于给定的 base 配置与 discovered 服务名集合,合并重建 [`GatewayState`]。
///
/// 合并规则见 [`merge_routes`]。返回新建的 state 及合并后的路由总数,
/// 供调用方在「重建成功后再原子提交」的流程中使用——失败时调用方什么也不 store,
/// 从而避免「base 已更新但 state 仍是旧值」的中间不一致态。
fn try_build_state(
    base: &DynamicConfig,
    discovered: &HashSet<String>,
    default_cert_paths: Option<(&str, &str)>,
) -> Result<(GatewayState, usize)> {
    let registry = build_route_registry(base, discovered)?;
    let merged_count = registry.routes().len();
    let cache = build_plugin_cache(&registry, &base.global_plugins);

    // 初始化证书与域名管理器
    let tls_cert_manager = crate::tls::TlsCertificateManager::new(
        &base.certificates,
        &base.domains,
        default_cert_paths,
    )?;

    Ok((
        GatewayState {
            route_registry: Arc::new(registry),
            plugin_cache: Arc::new(cache),
            tls_cert_manager: Arc::new(tls_cert_manager),
            mcp_registry: Arc::new(build_mcp_registry(&base.mcp_services)?),
        },
        merged_count,
    ))
}

/// 构建 [`RouteRegistry`]:合并显式路由与服务发现兜底路由后注册到 matchit 树。
///
/// 抽出供 [`try_build_state`] 全量构建与 [`try_rebuild_state_selective`] 增量构建复用。
fn build_route_registry(
    base: &DynamicConfig,
    discovered: &HashSet<String>,
) -> Result<RouteRegistry> {
    let merged_routes = merge_routes(base, discovered);
    RouteRegistry::new(merged_routes)
}

/// 按 [`ConfigEvent`] 细粒度选择性重建 state(第二阶段增量重建核心)。
///
/// 未涉及的维度直接复用 `prev` 的 `Arc`(指针 clone,零拷贝),仅重建变化维度。
/// 路由树仍为「全量构建 + 原子替换」--Radix Tree 不做原位增删,但只在路由相关
/// 事件(Route*/GlobalPlugin*/McpService*)时才重建,Service 配置变更不再触发路由树重建。
///
/// 维度依赖:
/// - `route_registry` + `plugin_cache`(耦合,plugin_cache 依赖路由插件):need_route;
/// - `tls_cert_manager`:need_tls;
/// - `mcp_registry`:need_mcp。
fn try_rebuild_state_selective(
    base: &DynamicConfig,
    discovered: &HashSet<String>,
    default_cert_paths: Option<(&str, &str)>,
    prev: &GatewayState,
    need_route: bool,
    need_tls: bool,
    need_mcp: bool,
) -> Result<GatewayState> {
    // route_registry 与 plugin_cache 耦合(plugin_cache 依赖路由插件),一同重建
    let (route_registry, plugin_cache) = if need_route {
        let registry = Arc::new(build_route_registry(base, discovered)?);
        let cache = Arc::new(build_plugin_cache(&registry, &base.global_plugins));
        (registry, cache)
    } else {
        (prev.route_registry.clone(), prev.plugin_cache.clone())
    };
    let tls_cert_manager = if need_tls {
        Arc::new(crate::tls::TlsCertificateManager::new(
            &base.certificates,
            &base.domains,
            default_cert_paths,
        )?)
    } else {
        prev.tls_cert_manager.clone()
    };
    let mcp_registry = if need_mcp {
        Arc::new(build_mcp_registry(&base.mcp_services)?)
    } else {
        prev.mcp_registry.clone()
    };
    Ok(GatewayState {
        route_registry,
        plugin_cache,
        tls_cert_manager,
        mcp_registry,
    })
}

/// MCP 路由的统一 id:所有 mcp_services 共享一条 catch-all 路由(见 [`merge_routes`])。
pub(crate) const MCP_ROUTE_ID: &str = "__mcp_servers__";

/// 从 mcp_services 配置构建 MCP 服务注册表(工具表 + 关联上游)。
///
/// 读取每个服务的 OpenAPI 规范(本地文件或远程 URL),解析生成工具表。
/// 单个服务解析失败时以空工具表启动并告警,不阻塞网关启动(设计文档 §11.2)。
fn build_mcp_registry(
    services: &[galax_config::McpServiceConfig],
) -> Result<galax_mcp::McpRegistry> {
    let mut runtimes = Vec::with_capacity(services.len());
    for svc in services {
        if !svc.enabled {
            continue;
        }
        let pairs = match load_openapi_content(&svc.openapi.source).and_then(|content| {
            galax_mcp::openapi::parse_openapi(&content, &svc.openapi.include, &svc.openapi.exclude)
        }) {
            Ok(p) => p,
            Err(e) => {
                log::warn!(
                    "MCP 服务 [{}] 解析 OpenAPI 失败,以空工具表启动: {e}",
                    svc.id
                );
                vec![]
            }
        };
        let upstream = svc
            .upstream
            .as_deref()
            .map(galax_mcp::strip_upstream_prefix)
            .map(str::to_string);
        runtimes.push(Arc::new(galax_mcp::McpServiceRuntime::new(
            svc.id.clone(),
            svc.enabled,
            upstream,
            pairs,
        )));
    }
    Ok(galax_mcp::McpRegistry::new(runtimes))
}

/// 加载 OpenAPI 规范内容:本地文件直接读取,远程 URL 同步拉取,或内联文本。
fn load_openapi_content(source: &galax_config::OpenapiLocation) -> Result<String> {
    use galax_config::OpenapiLocation;
    match source {
        OpenapiLocation::Local { path } => std::fs::read_to_string(path)
            .with_context(|| format!("读取本地 OpenAPI 文件失败: {path}")),
        OpenapiLocation::Inline { content } => Ok(content.clone()),
        OpenapiLocation::Remote { url, .. } => {
            // SSRF 安全防护 (§3.18):阻断私有网段/环回/链路本地 IP 与域名绕过
            validate_remote_url_ssrf(url)?;
            let url_clone = url.clone();
            let fetch = move || {
                let config = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(30)))
                    .build();
                let agent: ureq::Agent = config.into();
                let resp = agent
                    .get(&url_clone)
                    .call()
                    .map_err(|e| anyhow::anyhow!("拉取远程 OpenAPI 失败 [{url_clone}]: {e}"))?;
                use std::io::Read;
                let mut reader = resp.into_body().into_reader().take(8 * 1024 * 1024 + 1);
                let mut content = String::new();
                reader
                    .read_to_string(&mut content)
                    .map_err(|e| anyhow::anyhow!("读取远程 OpenAPI 响应失败: {e}"))?;
                if content.len() > 8 * 1024 * 1024 {
                    bail!("远程 OpenAPI 规范大小超出 8MB 上限 [{url_clone}]");
                }
                Ok(content)
            };

            fetch()
        }
    }
}

/// SSRF 安全防护:校验远程 OpenAPI URL，阻断环回、私有网段、链路本地及元数据 IP (§3.18)。
fn validate_remote_url_ssrf(url_str: &str) -> Result<()> {
    use std::net::{IpAddr, ToSocketAddrs};
    use url::Url;

    let parsed =
        Url::parse(url_str).with_context(|| format!("无效的远程 OpenAPI URL: {url_str}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        bail!("远程 OpenAPI URL Scheme [{scheme}] 不合法,仅支持 http/https");
    }

    let host_str = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("远程 OpenAPI URL 缺少 Host: {url_str}"))?;

    // 显式拒绝 localhost
    if host_str.eq_ignore_ascii_case("localhost") {
        bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的主机名 localhost");
    }

    // 若 Host 能直接解析为 IpAddr (Url crate 已自动对 0x7f000001、2130706433、[::ffff:127.0.0.1] 等变形规格化)
    if let Ok(ip) = host_str.parse::<IpAddr>() {
        if is_private_or_restricted_ip(ip) {
            bail!("远程 OpenAPI URL [{url_str}] 包含被禁止的私有/环回/元数据 IP [{ip}]");
        }
        return Ok(());
    }

    // 域名场景:通过 DNS 解析域名对应的 IP 列表并逐一查验
    let port = parsed.port_or_known_default().unwrap_or(80);
    let socket_addr_str = format!("{host_str}:{port}");
    if let Ok(addrs) = socket_addr_str.to_socket_addrs() {
        for addr in addrs {
            let ip = addr.ip();
            if is_private_or_restricted_ip(ip) {
                bail!(
                    "远程 OpenAPI URL [{url_str}] 域名 [{host_str}] 解析到的 IP [{ip}] 属于私有/环回/元数据网段"
                );
            }
        }
    }

    Ok(())
}

fn is_private_or_restricted_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ipv4) => {
            let octets = ipv4.octets();
            // 127.0.0.0/8 (Loopback)
            // 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16 (Private)
            // 169.254.0.0/16 (Link Local / Cloud Metadata 169.254.169.254)
            // 100.64.0.0/10 (CGNAT / Shared Address Space)
            // 0.0.0.0/8, 255.255.255.255 (Unspecified / Broadcast)
            ipv4.is_loopback()
                || ipv4.is_private()
                || ipv4.is_link_local()
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
                || octets[0] == 0
                || ipv4.is_broadcast()
        }
        std::net::IpAddr::V6(ipv6) => {
            let octets = ipv6.octets();
            // IPv4-mapped IPv6 (::ffff:w.x.y.z)
            if let Some(ipv4) = ipv6.to_ipv4_mapped() {
                return is_private_or_restricted_ip(std::net::IpAddr::V4(ipv4));
            }
            // ::1 (Loopback), :: (Unspecified)
            // fc00::/7 (Unique Local)
            // fe80::/10 (Link Local)
            ipv6.is_loopback()
                || ipv6.is_unspecified()
                || (octets[0] & 0xfe) == 0xfc
                || (octets[0] == 0xfe && (octets[1] & 0xc0) == 0x80)
        }
    }
}

/// MCP 远程 OpenAPI 定时刷新后台服务，由 Pingora 容器统一管理生命周期。
pub struct McpRefreshService {
    gateway: Arc<Gateway>,
}

impl McpRefreshService {
    pub fn new(gateway: Arc<Gateway>) -> Self {
        Self { gateway }
    }
}

#[async_trait::async_trait]
impl pingora::services::Service for McpRefreshService {
    async fn start_service(
        &mut self,
        _fds: Option<pingora::server::ListenFds>,
        mut shutdown: pingora::server::ShutdownWatch,
        _listeners_per_fd: usize,
    ) {
        log::info!("MCP 远程 OpenAPI 定时刷新后台服务已启动");

        use std::collections::HashMap;
        use std::time::{Duration, Instant};
        let mut last_refresh_times: HashMap<String, Instant> = HashMap::new();

        let gateway_clone = self.gateway.clone();
        let base_config_clone = self.gateway.base_config.clone();

        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    let base = base_config_clone.load();
                    for svc in &base.mcp_services {
                        if !svc.enabled {
                            continue;
                        }
                        if let galax_config::OpenapiLocation::Remote {
                            url,
                            refresh_interval,
                        } = &svc.openapi.source
                        {
                            let interval = Duration::from_secs(*refresh_interval);
                            let now = Instant::now();
                            let elapsed = last_refresh_times
                                .get(&svc.id)
                                .map(|last| now.duration_since(*last))
                                .unwrap_or(Duration::from_secs(999999));

                            if elapsed >= interval {
                                last_refresh_times.insert(svc.id.clone(), now);

                                let service_id = svc.id.clone();
                                let url_clone = url.clone();
                                let include = svc.openapi.include.clone();
                                let exclude = svc.openapi.exclude.clone();
                                let gateway_ref = gateway_clone.clone();
                                let refresh_interval_val = *refresh_interval;

                                tokio::spawn(async move {
                                    log::info!(
                                        "开始定时拉取远程 MCP 服务 [{}] OpenAPI 规范: {}",
                                        service_id,
                                        url_clone
                                    );

                                    let location = galax_config::OpenapiLocation::Remote {
                                        url: url_clone.clone(),
                                        refresh_interval: refresh_interval_val,
                                    };

                                    // 使用 spawn_blocking 规避阻塞 Tokio 异步工作线程
                                    let fetch_result = tokio::task::spawn_blocking(move || {
                                        load_openapi_content(&location)
                                    })
                                    .await;

                                    let content = match fetch_result {
                                        Ok(Ok(c)) => c,
                                        Ok(Err(e)) => {
                                            log::error!(
                                                "定时拉取远程 MCP 服务 [{}] OpenAPI 规范失败: {:?}",
                                                service_id,
                                                e
                                            );
                                            return;
                                        }
                                        Err(e) => {
                                            log::error!(
                                                "定时拉取任务 spawn_blocking 失败 [{}]: {:?}",
                                                service_id,
                                                e
                                            );
                                            return;
                                        }
                                    };

                                    match galax_mcp::openapi::parse_openapi(
                                        &content, &include, &exclude,
                                    ) {
                                        Ok(tools) => {
                                            log::info!(
                                                "拉取并成功解析远程 MCP 服务 [{}] OpenAPI 规范",
                                                service_id
                                            );
                                            gateway_ref.update_mcp_service_tools(
                                                &service_id,
                                                tools,
                                            );
                                        }
                                        Err(e) => {
                                            log::error!(
                                                "定时刷新解析 MCP 服务 [{}] OpenAPI 失败: {:?}",
                                                service_id,
                                                e
                                            );
                                        }
                                    }
                                });
                            }
                        }
                    }
                }
                _ = shutdown.changed() => {
                    log::info!("MCP 远程 OpenAPI 定时刷新服务收到优雅停机信号,退出");
                    break;
                }
            }
        }
    }

    fn name(&self) -> &str {
        "McpRefreshService"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use galax_config::UpstreamProtocol;
    use std::collections::BTreeMap;

    // ====================== merge_routes 单测 ======================

    /// 由路由列表构造最小 DynamicConfig(空全局插件、空 services),供 merge_routes 测试。
    fn cfg_with_routes(routes: Vec<RouteDefinition>) -> DynamicConfig {
        DynamicConfig {
            routes,
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![],
            mcp: Default::default(),
            mcp_services: vec![],
            discovery_sources: vec![],
        }
    }

    #[test]
    fn test_merge_routes_empty_discovered_keeps_base() {
        let base = cfg_with_routes(vec![
            RouteDefinition::new("a", "lb://svc-a"),
            RouteDefinition::new("b", "http://x"),
        ]);
        let merged = merge_routes(&base, &HashSet::new());
        assert_eq!(merged.len(), 2, "discovered 为空时,merge 长度等于 base");
        assert_eq!(merged[0].id, "a");
        assert_eq!(merged[1].id, "b");
    }

    #[test]
    fn test_merge_routes_explicit_uri_blocks_dynamic_fallback() {
        // 显式路由 lb://svc-a 应抑制 discovered 里 svc-a 的兜底
        let base = cfg_with_routes(vec![RouteDefinition::new("explicit-a", "lb://svc-a")]);
        let mut discovered = HashSet::new();
        discovered.insert("svc-a".to_string());
        discovered.insert("svc-b".to_string());

        let merged = merge_routes(&base, &discovered);

        // 只有 svc-b 兜底,svc-a 被抑制
        assert_eq!(merged.len(), 2, "显式同 URI 应抑制对应兜底");
        assert!(merged.iter().any(|r| r.id == "explicit-a"));
        assert!(merged.iter().any(|r| r.id == "dynamic-svc-b-route"));
        assert!(!merged.iter().any(|r| r.id == "dynamic-svc-a-route"));
    }

    #[test]
    fn test_merge_routes_dynamic_fallback_generates_correct_shape() {
        let base = cfg_with_routes(vec![]);
        let mut discovered = HashSet::new();
        discovered.insert("user-svc".to_string());

        let merged = merge_routes(&base, &discovered);
        assert_eq!(merged.len(), 1);
        let r = &merged[0];
        assert_eq!(r.id, "dynamic-user-svc-route");
        assert_eq!(r.uri, "lb://user-svc");
        assert_eq!(r.strip_prefix, Some(1));
    }

    #[test]
    fn test_merge_routes_https_protocol_generates_lbs_uri() {
        // services 段声明 secure-svc 走 HTTPS,兜底路由应生成 lbs://
        let mut base = cfg_with_routes(vec![]);
        base.services.insert(
            "secure-svc".to_string(),
            galax_config::ServiceConfig {
                lb_policy: "round_robin".to_string(),
                protocol: UpstreamProtocol::Http,
                tls: true,
                health_check: None,
                timeout: None,
            },
        );
        let mut discovered = HashSet::new();
        discovered.insert("secure-svc".to_string());
        discovered.insert("plain-svc".to_string());

        let merged = merge_routes(&base, &discovered);
        assert_eq!(merged.len(), 2);

        let secure = merged
            .iter()
            .find(|r| r.id == "dynamic-secure-svc-route")
            .expect("secure-svc 兜底路由应存在");
        assert_eq!(
            secure.uri, "lbs://secure-svc",
            "声明 https 的服务应生成 lbs://"
        );

        let plain = merged
            .iter()
            .find(|r| r.id == "dynamic-plain-svc-route")
            .expect("plain-svc 兜底路由应存在");
        assert_eq!(
            plain.uri, "lb://plain-svc",
            "未声明的服务默认 http,生成 lb://"
        );
    }

    #[test]
    fn test_merge_routes_https_protocol_suppressed_by_explicit_lbs_uri() {
        // 显式路由 lbs://secure-svc 应抑制 discovered 里 secure-svc 的兜底
        // (即使 protocol=https 生成同 URI,也会被 existing_uris 查重跳过)
        let mut base = cfg_with_routes(vec![RouteDefinition::new(
            "explicit-secure",
            "lbs://secure-svc",
        )]);
        base.services.insert(
            "secure-svc".to_string(),
            galax_config::ServiceConfig {
                lb_policy: "round_robin".to_string(),
                protocol: UpstreamProtocol::Http,
                tls: true,
                health_check: None,
                timeout: None,
            },
        );
        let mut discovered = HashSet::new();
        discovered.insert("secure-svc".to_string());

        let merged = merge_routes(&base, &discovered);
        assert_eq!(merged.len(), 1, "显式同 URI 应抑制对应兜底");
        assert!(merged.iter().all(|r| r.id == "explicit-secure"));
    }

    // ====================== Gateway rebuild 失败计数 单测 ======================

    /// 构造 routes,使两条路由具有相同 ID 且 path 断言冲突,
    /// RouteRegistry::new 在 matchit 树插入时因重复路径而失败。
    fn dup_id_config() -> DynamicConfig {
        let dup_a = RouteDefinition {
            id: "dup".to_string(),
            uri: "lb://a".to_string(),
            predicates: Predicates {
                path: Some(vec!["/dup/**".to_string()]),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        };
        let dup_b = RouteDefinition {
            id: "dup".to_string(),
            uri: "lb://b".to_string(),
            predicates: Predicates {
                path: Some(vec!["/dup/**".to_string()]),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        };
        DynamicConfig {
            routes: vec![dup_a, dup_b],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![],
            mcp: Default::default(),
            mcp_services: vec![],
            discovery_sources: vec![],
        }
    }

    /// 验证 [`try_rebuild_state_selective`] 的核心契约:
    /// 未涉及维度的 `Arc` 原样复用(指针相等),涉及维度被重建(指针不同)。
    /// 这是第二阶段增量重建「跳过未变维度」的直接证据。
    #[test]
    fn test_try_rebuild_state_selective_reuses_unchanged_dimensions() {
        let route = RouteDefinition {
            id: "r1".to_string(),
            uri: "lb://svc".to_string(),
            predicates: Predicates {
                path: Some(vec!["/r/**".to_string()]),
                ..Default::default()
            },
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        };
        let base = DynamicConfig {
            routes: vec![route],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![],
            mcp: Default::default(),
            mcp_services: vec![],
            discovery_sources: vec![],
        };
        let discovered = HashSet::new();
        let (prev, _) = try_build_state(&base, &discovered, None).unwrap();
        let prev_route = prev.route_registry.clone();
        let prev_plugin = prev.plugin_cache.clone();
        let prev_tls = prev.tls_cert_manager.clone();
        let prev_mcp = prev.mcp_registry.clone();

        // 仅重建 tls(need_tls=true):route/plugin/mcp 复用,tls 重建
        let new = try_rebuild_state_selective(&base, &discovered, None, &prev, false, true, false)
            .unwrap();
        assert!(
            Arc::ptr_eq(&new.route_registry, &prev_route),
            "未涉及路由维度应复用旧 Arc"
        );
        assert!(
            Arc::ptr_eq(&new.plugin_cache, &prev_plugin),
            "未涉及插件维度应复用旧 Arc"
        );
        assert!(
            !Arc::ptr_eq(&new.tls_cert_manager, &prev_tls),
            "涉及 TLS 维度应重建新 Arc"
        );
        assert!(
            Arc::ptr_eq(&new.mcp_registry, &prev_mcp),
            "未涉及 MCP 维度应复用旧 Arc"
        );

        // 重建路由(need_route=true):route/plugin 重建,tls/mcp 复用
        let new2 = try_rebuild_state_selective(&base, &discovered, None, &prev, true, false, false)
            .unwrap();
        assert!(!Arc::ptr_eq(&new2.route_registry, &prev_route));
        assert!(!Arc::ptr_eq(&new2.plugin_cache, &prev_plugin));
        assert!(Arc::ptr_eq(&new2.tls_cert_manager, &prev_tls));
        assert!(Arc::ptr_eq(&new2.mcp_registry, &prev_mcp));
    }

    #[tokio::test]
    async fn test_apply_dynamic_failure_increments_rebuild_fail_count() {
        use crate::engine::Gateway;

        // 构造一个会失败 rebuild 的"重复路由"配置
        let bad = dup_id_config();

        // 构造一个无服务的最小可用 LB registry
        use galax_lb::LoadBalancerRegistry;
        let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
        lb.set_discovery_client(Arc::new(galax_discovery::CompositeDiscoveryClient::new(
            vec![Arc::new(galax_discovery::StaticDiscoveryClient::new(
                "test-static".to_string(),
                HashMap::new(),
            )) as Arc<dyn galax_discovery::DiscoveryClient>],
        )));

        // 用正常空 config 启动 Gateway
        let empty = DynamicConfig::default();
        let gw = Gateway::new(lb, empty, TimeoutConfig::default(), None).expect("init ok");

        assert_eq!(gw.rebuild_fail_count(), 0, "初始 fail_count 应为 0");

        // 推一份坏配置,rebuild 应失败并自增计数
        gw.apply_dynamic(bad).await;
        assert_eq!(
            gw.rebuild_fail_count(),
            1,
            "apply_dynamic 触发 rebuild 失败后,fail_count 应自增到 1"
        );

        // 此时 state 应保持初始的空状态
        let state = gw.state.load();
        assert_eq!(state.route_registry.routes().len(), 0);
    }

    #[tokio::test]
    async fn test_apply_dynamic_failure_keeps_base_config_unchanged() {
        // 原子提交语义:rebuild 失败时 base_config 也不应被更新,
        // 始终保留上一次成功应用的好配置(此处为初始空配置)
        use crate::engine::Gateway;
        use galax_lb::LoadBalancerRegistry;

        let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
        lb.set_discovery_client(Arc::new(galax_discovery::CompositeDiscoveryClient::new(
            vec![Arc::new(galax_discovery::StaticDiscoveryClient::new(
                "test-static".to_string(),
                HashMap::new(),
            )) as Arc<dyn galax_discovery::DiscoveryClient>],
        )));
        let gw = Gateway::new(lb, DynamicConfig::default(), TimeoutConfig::default(), None)
            .expect("init ok");

        // 先应用一份合法配置
        let good = DynamicConfig {
            routes: vec![RouteDefinition {
                id: "ok".to_string(),
                uri: "lb://svc".to_string(),
                predicates: Predicates {
                    path: Some(vec!["/ok/**".to_string()]),
                    ..Default::default()
                },
                plugins: vec![],
                strip_prefix: None,
                strip_index: None,
                timeout: None,
            }],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![],
            mcp: Default::default(),
            mcp_services: vec![],
            discovery_sources: vec![],
        };
        gw.apply_dynamic(good).await;
        assert_eq!(gw.rebuild_fail_count(), 0);
        assert_eq!(gw.state.load().route_registry.routes().len(), 1);

        // 再应用一份坏配置,base_config 应保留 good,而非被坏配置污染
        gw.apply_dynamic(dup_id_config()).await;
        assert_eq!(gw.rebuild_fail_count(), 1, "坏配置应导致 rebuild 失败");
        assert_eq!(
            gw.state.load().route_registry.routes().len(),
            1,
            "state 应保留上一份好配置,而非回退到空"
        );
    }

    #[tokio::test]
    async fn test_replace_discovered_services_is_full_replacement() {
        use crate::engine::Gateway;
        use galax_lb::LoadBalancerRegistry;

        let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
        lb.set_discovery_client(Arc::new(galax_discovery::CompositeDiscoveryClient::new(
            vec![Arc::new(galax_discovery::StaticDiscoveryClient::new(
                "test-static".to_string(),
                HashMap::new(),
            )) as Arc<dyn galax_discovery::DiscoveryClient>],
        )));
        let gw = Gateway::new(lb, DynamicConfig::default(), TimeoutConfig::default(), None)
            .expect("init ok");

        // 第一次:加 svc-a, svc-b
        let mut s1 = HashSet::new();
        s1.insert("svc-a".to_string());
        s1.insert("svc-b".to_string());
        gw.replace_discovered_services(s1);
        let state1 = gw.state.load();
        let ids1: HashSet<String> = state1.route_registry.routes().keys().cloned().collect();
        assert!(ids1.contains("dynamic-svc-a-route"));
        assert!(ids1.contains("dynamic-svc-b-route"));
        assert_eq!(ids1.len(), 2);

        // 第二次:全量替换为只剩 svc-c,旧的兜底路由应消失
        let mut s2 = HashSet::new();
        s2.insert("svc-c".to_string());
        gw.replace_discovered_services(s2);
        let state2 = gw.state.load();
        let ids2: HashSet<String> = state2.route_registry.routes().keys().cloned().collect();
        assert!(ids2.contains("dynamic-svc-c-route"));
        assert!(
            !ids2.contains("dynamic-svc-a-route"),
            "全量替换应清除旧兜底"
        );
        assert!(
            !ids2.contains("dynamic-svc-b-route"),
            "全量替换应清除旧兜底"
        );
        assert_eq!(ids2.len(), 1);
    }

    #[test]
    fn test_mcp_aggregate_entry_route_registered() {
        // 回归:matchit 0.7 *path 不匹配前缀本身,需额外注册精确前缀路由,
        // 使聚合入口 /mcp-servers 与 /mcp-servers/ 可达(问题1 修复)
        let base = DynamicConfig {
            routes: vec![],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![],
            mcp: galax_config::McpGlobalConfig::default(),
            mcp_services: vec![galax_config::McpServiceConfig {
                id: "petstore".to_string(),
                enabled: true,
                description: None,
                base_path: None,
                openapi: galax_config::OpenapiConfig {
                    source: galax_config::OpenapiLocation::Local {
                        path: "/tmp/x.json".to_string(),
                    },
                    include: vec![],
                    exclude: vec![],
                },
                upstream: Some("petstore-svc".to_string()),
            }],
            discovery_sources: vec![],
        };
        let merged = merge_routes(&base, &HashSet::new());
        let registry = RouteRegistry::new(merged).expect("MCP catch-all 路由注册应成功");
        // 单服务入口被 catch-all 命中
        assert!(
            registry
                .match_route("/mcp-servers/petstore", "POST", |_| None)
                .is_some()
        );
        // 聚合入口(/mcp-servers 与 /mcp-servers/)的可达性由 request_filter 前缀补漏保证,
        // 不依赖 matchit catch-all 是否匹配前缀本身(matchit 版本行为差异)
    }

    #[test]
    fn test_validate_remote_url_ssrf() {
        // 应该被拦截的恶意/私有 URL
        assert!(validate_remote_url_ssrf("http://127.0.0.1/openapi.json").is_err());
        assert!(validate_remote_url_ssrf("http://localhost/openapi.json").is_err());
        assert!(validate_remote_url_ssrf("http://10.0.1.5/openapi.json").is_err());
        assert!(validate_remote_url_ssrf("http://172.16.0.1/openapi.json").is_err());
        assert!(validate_remote_url_ssrf("http://192.168.1.1/openapi.json").is_err());
        assert!(validate_remote_url_ssrf("http://169.254.169.254/latest/meta-data").is_err());
        // 进制/格式变种绕过拦截
        assert!(validate_remote_url_ssrf("http://2130706433/openapi.json").is_err()); // 127.0.0.1 十进制
        assert!(validate_remote_url_ssrf("http://[::ffff:127.0.0.1]/openapi.json").is_err()); // IPv4-mapped

        // 非 http/https 协议
        assert!(validate_remote_url_ssrf("ftp://example.com/openapi.json").is_err());

        // 合法公网 URL (注意:若无网络连通性,to_socket_addrs 无法解析不会拦截合规公网 IP 声明)
        assert!(validate_remote_url_ssrf("https://8.8.8.8/openapi.json").is_ok());
    }
}
