use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use arc_swap::ArcSwap;

use galax_config::startup::TimeoutConfig;
use galax_config::{DynamicConfig, UpstreamProtocol};
use galax_lb::LoadBalancerRegistry;
use galax_plugin::{GatewayPlugin, create_plugin};
use galax_router::{PluginDefinition, Predicates, RouteDefinition, RouteRegistry};

/// 网关运行期核心状态，保证路由树与插件执行链更新的绝对原子一致性
pub struct GatewayState {
    pub route_registry: Arc<RouteRegistry>,
    #[allow(clippy::type_complexity)]
    pub plugin_cache: Arc<HashMap<String, Arc<[Arc<dyn GatewayPlugin>]>>>,
    pub tls_cert_manager: Arc<crate::tls::TlsCertificateManager>,
}

/// 网关运行时。
///
/// 数据面运行状态由两条输入源合并得到:
/// 1. `base_config` —— 来自 [`ConfigSource`](galax_config::ConfigSource) 的动态配置基线,
///    包含显式路由 / 全局插件 / 服务级策略;
/// 2. `discovered_services` —— 来自服务发现的服务名集合,用于自动生成 `/<service>/**` 兜底路由。
///
/// 二者变更均通过对应的 `apply_*` / `replace_*` 方法进入,再触发一次
/// [`Gateway::try_build_state`] 内的原子合并重建,由此避免两条输入源相互覆盖导致的漂移。
///
/// 注:所有 [`ArcSwap`] 均由 `Arc` 包裹,使 [`Gateway::clone`] 与后台服务共享同一个容器,
/// 从而保证 [`http_proxy_service`](pingora::proxy::http_proxy_service) 内的 `Gateway`
/// 副本能够看到后台服务对 state 的原子更新。
pub struct Gateway {
    /// 路由匹配 + 插件缓存的原子状态实体(热路径读)
    pub state: Arc<ArcSwap<GatewayState>>,

    /// 负载均衡器注册表(管理所有微服务的懒加载 LB)
    pub lb_registry: Arc<LoadBalancerRegistry>,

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

    /// 动态配置源，用于控制面读写配置
    pub config_source: Arc<std::sync::RwLock<Option<Arc<dyn galax_config::ConfigSource>>>>,

    /// 配置源就绪通知，供 ConsoleService 等外部组件等待 config_source 变为 Some
    pub config_source_notify: Arc<tokio::sync::Notify>,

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
    for (route_id, route) in route_registry.get_routes() {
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
/// - 兜底路由到后端的协议由 [`ServiceConfig::scheme`](galax_config::ServiceConfig)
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
        let scheme = service_cfg.map(|s| s.scheme).unwrap_or_default();
        let tls = service_cfg.map(|s| s.tls).unwrap_or_default();
        let target_uri = match (scheme, tls) {
            (UpstreamProtocol::Http, false) => format!("lb://{}", svc),
            (UpstreamProtocol::Http, true) => format!("lbs://{}", svc),
            (UpstreamProtocol::Http2, false) => format!("lb:h2c://{}", svc),
            (UpstreamProtocol::Http2, true) => format!("lb:h2://{}", svc),
            (UpstreamProtocol::Websocket, false) => format!("lb:ws://{}", svc),
            (UpstreamProtocol::Websocket, true) => format!("lb:wss://{}", svc),
        };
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

    merged
}

impl Gateway {
    /// 获取当前网关内存中真实生效的动态配置基线快照。
    pub fn get_current_config(&self) -> Arc<DynamicConfig> {
        self.base_config.load_full()
    }

    /// 同步更新网关内存中的期望配置镜像。
    ///
    /// 供控制台写入接口使用，在物理写盘成功后，同步在内存中替换镜像。
    /// 这保证了控制台在“写后即读”的后续 GET 请求中能立刻看到最新的期望配置，消除了文件 Watcher 的调度延迟。
    pub fn update_base_config(&self, new_config: DynamicConfig) {
        self.base_config.store(Arc::new(new_config));
    }

    /// 创建一个新的网关实例。
    ///
    /// 以传入的 `initial_config` 作为初始基线构建状态。主流程中,
    /// `main.rs` 以空配置([`DynamicConfig::default`])启动网关,随后由
    /// `ConfigSourceService` 在 Pingora Runtime 内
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
        Ok(Self {
            state: Arc::new(ArcSwap::new(Arc::new(state))),
            lb_registry,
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
            config_source: Arc::new(std::sync::RwLock::new(None)),
            config_source_notify: Arc::new(tokio::sync::Notify::new()),
            default_cert_paths,
        })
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
    pub async fn apply_dynamic(&self, config: DynamicConfig) {
        let discovered = self.discovered_services.load_full();
        let base_routes_count = config.routes.len();

        // 预提取 LB 策略,供重建成功后热切换(独立维度)
        let new_policies: HashMap<String, String> = config
            .services
            .iter()
            .map(|(k, v)| (k.clone(), v.lb_policy.clone()))
            .collect();

        // 1. 预重建 state:失败则 base_config / state / LB 全部不动,实现原子性
        let default_paths = self
            .default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()));
        let (new_state, merged_count) = match try_build_state(&config, &discovered, default_paths) {
            Ok(x) => x,
            Err(e) => {
                let prev = self.rebuild_fail_count.fetch_add(1, Ordering::Relaxed);
                // 用 inc() 而非 set(prev+1):两个后台 Service 可能并发失败,
                // set 会在交错下回退;Counter 的 inc() 原子递增,保证单调。
                crate::metrics::CONFIG_REBUILD_FAILURES.inc();
                log::error!(
                    "应用动态配置失败:重建 RouteRegistry 失败,保留旧配置与旧状态(累计失败 {} -> {}): {:?}",
                    prev,
                    prev + 1,
                    e
                );
                return;
            }
        };

        // 2. 重建成功,原子提交:base 与 state 同步替换
        // 提前提取健康检查配置(在 config 被 move 之前)
        let hc_configs: HashMap<String, Option<galax_config::dynamic::HealthCheckConfig>> = config
            .services
            .iter()
            .map(|(k, v)| (k.clone(), v.health_check.clone()))
            .collect();
        self.base_config.store(Arc::new(config));
        self.state.store(Arc::new(new_state));
        // 首次成功应用配置后标记就绪,供 /ready 健康检查放行(幂等)
        self.mark_ready();
        // 同步当前生效路由总数到指标
        crate::metrics::ROUTES_COUNT.set(merged_count as i64);
        log::info!(
            "网关状态热更新:路由总数 {} (配置文件 {} 条, 自动发现服务共 {} 个, 实际生成兜底路由 {} 条)",
            merged_count,
            base_routes_count,
            discovered.len(),
            merged_count.saturating_sub(base_routes_count)
        );

        // 3. LB 策略热切换(独立维度,在路由已生效后)
        self.lb_registry.apply_policies(new_policies).await;

        // 4. 健康检查配置热更新(独立维度,原位替换检查器,不驱逐 LB)
        self.lb_registry
            .apply_health_check_configs(hc_configs)
            .await;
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

        let default_paths = self
            .default_cert_paths
            .as_ref()
            .map(|(c, k)| (c.as_str(), k.as_str()));
        let (new_state, merged_count) = match try_build_state(&base, &services, default_paths) {
            Ok(x) => x,
            Err(e) => {
                let prev = self.rebuild_fail_count.fetch_add(1, Ordering::Relaxed);
                // 用 inc() 而非 set(prev+1):两个后台 Service 可能并发失败,
                // set 会在交错下回退;Counter 的 inc() 原子递增,保证单调。
                crate::metrics::CONFIG_REBUILD_FAILURES.inc();
                log::error!(
                    "应用服务发现变更失败:重建 RouteRegistry 失败,保留旧状态(累计失败 {} -> {}): {:?}",
                    prev,
                    prev + 1,
                    e
                );
                return;
            }
        };

        // 重建成功,原子提交:discovered 与 state 同步替换
        self.discovered_services.store(Arc::new(services));
        self.state.store(Arc::new(new_state));
        // 首次成功应用服务发现变更后标记就绪(与 apply_dynamic 共享 ready 标志,幂等)
        self.mark_ready();
        // 同步当前生效路由总数到指标
        crate::metrics::ROUTES_COUNT.set(merged_count as i64);
        log::info!(
            "网关状态已原子热更新(服务发现驱动):合并后路由总数 {} (base 显式 {} 条, 自动发现服务共 {} 个, 实际生成兜底路由 {} 条)",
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
        self.state.load().route_registry.get_routes().len()
    }

    /// 注册当前生效的动态配置源
    pub fn set_config_source(&self, source: Arc<dyn galax_config::ConfigSource>) {
        *self.config_source.write().unwrap() = Some(source);
        self.config_source_notify.notify_waiters();
    }

    /// 获取当前生效的动态配置源
    pub fn get_config_source(&self) -> Option<Arc<dyn galax_config::ConfigSource>> {
        self.config_source.read().unwrap().clone()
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
    let merged_routes = merge_routes(base, discovered);
    let merged_count = merged_routes.len();
    let registry = RouteRegistry::new(merged_routes)?;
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
        },
        merged_count,
    ))
}

impl Clone for Gateway {
    /// **浅克隆**:所有 `Arc<ArcSwap<...>>` 容器共享,内部状态对所有副本可见。
    ///
    /// 这是有意为之:`http_proxy_service` 拿到的副本与后台服务持有的 `Arc<Gateway>`
    /// 共享同一份 state 容器,后台服务的 `apply_*` 更新能被热路径的 ProxyHttp
    /// 实现即时看到。若需要真正独立的 Gateway 实例,请重新 [`Gateway::new`],
    /// 而不是 clone。
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            lb_registry: self.lb_registry.clone(),
            base_config: self.base_config.clone(),
            discovered_services: self.discovered_services.clone(),
            rebuild_fail_count: self.rebuild_fail_count.clone(),
            global_connect_timeout: self.global_connect_timeout,
            global_read_timeout: self.global_read_timeout,
            global_write_timeout: self.global_write_timeout,
            global_idle_timeout: self.global_idle_timeout,
            global_tcp_keepalive_idle: self.global_tcp_keepalive_idle,
            global_tcp_keepalive_interval: self.global_tcp_keepalive_interval,
            global_tcp_keepalive_count: self.global_tcp_keepalive_count,
            ready: self.ready.clone(),
            config_source: self.config_source.clone(),
            config_source_notify: self.config_source_notify.clone(),
            default_cert_paths: self.default_cert_paths.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn test_merge_routes_https_scheme_generates_lbs_uri() {
        // services 段声明 secure-svc 走 HTTPS,兜底路由应生成 lbs://
        let mut base = cfg_with_routes(vec![]);
        base.services.insert(
            "secure-svc".to_string(),
            galax_config::ServiceConfig {
                lb_policy: "round_robin".to_string(),
                scheme: UpstreamProtocol::Http,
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
    fn test_merge_routes_https_scheme_suppressed_by_explicit_lbs_uri() {
        // 显式路由 lbs://secure-svc 应抑制 discovered 里 secure-svc 的兜底
        // (即使 scheme=https 生成同 URI,也会被 existing_uris 查重跳过)
        let mut base = cfg_with_routes(vec![RouteDefinition::new(
            "explicit-secure",
            "lbs://secure-svc",
        )]);
        base.services.insert(
            "secure-svc".to_string(),
            galax_config::ServiceConfig {
                lb_policy: "round_robin".to_string(),
                scheme: UpstreamProtocol::Http,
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
        }
    }

    #[tokio::test]
    async fn test_apply_dynamic_failure_increments_rebuild_fail_count() {
        use crate::engine::Gateway;

        // 构造一个会失败 rebuild 的"重复路由"配置
        let bad = dup_id_config();

        // 构造一个无服务的最小可用 LB registry
        use galax_lb::LoadBalancerRegistry;
        let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
        lb.set_discovery_client(Arc::new(
            galax_discovery::StaticDiscoveryClient::new(HashMap::new()),
        ) as Arc<dyn galax_discovery::DiscoveryClient>);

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
        assert_eq!(state.route_registry.get_routes().len(), 0);
    }

    #[tokio::test]
    async fn test_apply_dynamic_failure_keeps_base_config_unchanged() {
        // 原子提交语义:rebuild 失败时 base_config 也不应被更新,
        // 始终保留上一次成功应用的好配置(此处为初始空配置)
        use crate::engine::Gateway;
        use galax_lb::LoadBalancerRegistry;

        let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
        lb.set_discovery_client(Arc::new(
            galax_discovery::StaticDiscoveryClient::new(HashMap::new()),
        ) as Arc<dyn galax_discovery::DiscoveryClient>);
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
        };
        gw.apply_dynamic(good).await;
        assert_eq!(gw.rebuild_fail_count(), 0);
        assert_eq!(gw.state.load().route_registry.get_routes().len(), 1);

        // 再应用一份坏配置,base_config 应保留 good,而非被坏配置污染
        gw.apply_dynamic(dup_id_config()).await;
        assert_eq!(gw.rebuild_fail_count(), 1, "坏配置应导致 rebuild 失败");
        assert_eq!(
            gw.state.load().route_registry.get_routes().len(),
            1,
            "state 应保留上一份好配置,而非回退到空"
        );
    }

    #[tokio::test]
    async fn test_replace_discovered_services_is_full_replacement() {
        use crate::engine::Gateway;
        use galax_lb::LoadBalancerRegistry;

        let lb = Arc::new(LoadBalancerRegistry::new(HashMap::new()));
        lb.set_discovery_client(Arc::new(
            galax_discovery::StaticDiscoveryClient::new(HashMap::new()),
        ) as Arc<dyn galax_discovery::DiscoveryClient>);
        let gw = Gateway::new(lb, DynamicConfig::default(), TimeoutConfig::default(), None)
            .expect("init ok");

        // 第一次:加 svc-a, svc-b
        let mut s1 = HashSet::new();
        s1.insert("svc-a".to_string());
        s1.insert("svc-b".to_string());
        gw.replace_discovered_services(s1);
        let state1 = gw.state.load();
        let ids1: HashSet<String> = state1.route_registry.get_routes().keys().cloned().collect();
        assert!(ids1.contains("dynamic-svc-a-route"));
        assert!(ids1.contains("dynamic-svc-b-route"));
        assert_eq!(ids1.len(), 2);

        // 第二次:全量替换为只剩 svc-c,旧的兜底路由应消失
        let mut s2 = HashSet::new();
        s2.insert("svc-c".to_string());
        gw.replace_discovered_services(s2);
        let state2 = gw.state.load();
        let ids2: HashSet<String> = state2.route_registry.get_routes().keys().cloned().collect();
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
}
