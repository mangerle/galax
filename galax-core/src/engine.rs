use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::Result;
use arc_swap::ArcSwap;

use galax_config_source::DynamicConfig;
use galax_lb::LoadBalancerRegistry;
use galax_plugin::{create_plugin, GatewayPlugin};
use galax_router::{PluginDefinition, Predicate, RouteDefinition, RouteRegistry};

/// 网关运行期核心状态,保证路由树与插件执行链更新的绝对原子一致性
pub struct GatewayState {
    pub route_registry: Arc<RouteRegistry>,
    pub plugin_cache: Arc<HashMap<String, Vec<Arc<dyn GatewayPlugin>>>>,
}

/// 网关运行时。
///
/// 数据面运行状态由两条输入源合并得到:
/// 1. `base_config` —— 来自 [`ConfigSource`](galax_config_source::ConfigSource) 的动态配置基线,
///    包含显式路由 / 全局插件 / 服务级策略;
/// 2. `discovered_services` —— 来自服务发现的服务名集合,用于自动生成 `/<service>/**` 兜底路由。
///
/// 二者变更均通过对应的 `apply_*` / `replace_*` 方法进入,再触发一次
/// [`Gateway::rebuild_state`] 内的原子合并重建,由此避免两条输入源相互覆盖导致的漂移。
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
    base_config: Arc<ArcSwap<DynamicConfig>>,

    /// 服务发现衍生的服务名集合;开启 `dynamic_route` 时由后台任务维护。
    /// 私有,外部不应直接读写,一律通过 [`replace_discovered_services`](Self::replace_discovered_services) 进入。
    discovered_services: Arc<ArcSwap<HashSet<String>>>,

    /// 重建失败的累计次数。仅作可观测性,不影响功能。
    /// `rebuild_state` 失败会自增,外部可通过 [`rebuild_fail_count`](Self::rebuild_fail_count) 读取。
    rebuild_fail_count: Arc<AtomicU64>,
}

/// 针对给定的路由表和全局插件列表,构建对应的插件缓存,并在此阶段执行基于 order 优先级的预合并排序。
pub fn build_plugin_cache(
    route_registry: &RouteRegistry,
    global_plugins: &[PluginDefinition],
) -> HashMap<String, Vec<Arc<dyn GatewayPlugin>>> {
    // 1. 预先解析全局插件及其优先级
    let mut global_list = Vec::new();
    for def in global_plugins {
        if let Some(plugin) = create_plugin(def) {
            global_list.push((plugin, def.order));
        }
    }

    let mut plugin_map = HashMap::new();

    // 2. 遍历路由并进行混合稳定排序
    for (route_id, route) in route_registry.get_routes() {
        let mut merged_list = global_list.clone(); // 拷贝 Arc 指针和对应的 order

        for def in &route.plugins {
            if let Some(plugin) = create_plugin(def) {
                merged_list.push((plugin, def.order));
            }
        }

        // 按照 order 优先级从小到大稳定排序,order 越小越先执行
        merged_list.sort_by_key(|item| item.1);

        // 提取最终有序的插件特征对象列表
        let route_chain: Vec<Arc<dyn GatewayPlugin>> = merged_list.into_iter().map(|item| item.0).collect();
        plugin_map.insert(route_id.clone(), route_chain);
    }
    plugin_map
}

/// 合并「显式路由(base.routes)」与「服务发现衍生兜底路由」。
///
/// 合并规则:
/// - 显式路由完整保留(优先);
/// - 对 discovered 中的每个服务名 `svc`,仅在 base 中**不存在同 URI** 的显式路由时
///   才追加一条 `lb://svc` 的兜底路由,避免配置文件里的精细路由被自动路由回退掉。
///
/// 复杂度:O(B + D),其中 B = base.len(),D = discovered.len()。
/// 通过把 base 的 URI 预收集到 HashSet 做 O(1) 查重,避免朴素 N² 实现。
fn merge_routes(
    base: &[RouteDefinition],
    discovered: &HashSet<String>,
) -> Vec<RouteDefinition> {
    let mut merged = base.to_vec();

    // 把 base 路由的 URI 收集到 HashSet,O(B) 构建,O(1) 查询
    let existing_uris: HashSet<&str> = base.iter().map(|r| r.uri.as_str()).collect();

    for svc in discovered.iter() {
        let target_uri = format!("lb://{}", svc);
        if existing_uris.contains(target_uri.as_str()) {
            // 已存在同目标的显式路由,跳过兜底
            continue;
        }
        merged.push(RouteDefinition {
            id: format!("dynamic-{}-route", svc),
            uri: target_uri,
            predicates: vec![Predicate::Path(format!("/{}/**", svc))],
            plugins: vec![],
            strip_prefix: Some(1),
            strip_index: None,
        });
    }

    merged
}

impl Gateway {
    /// 创建一个新的网关实例。
    ///
    /// 调用方须先通过 [`ConfigSource::load_config`](galax_config_source::ConfigSource::load_config)
    /// 拉取初始 [`DynamicConfig`],再传入本方法完成状态构建。
    pub fn new(
        lb_registry: Arc<LoadBalancerRegistry>,
        initial_config: DynamicConfig,
    ) -> Result<Self> {
        let state = build_state(&initial_config, &HashSet::new())?;
        Ok(Self {
            state: Arc::new(ArcSwap::new(Arc::new(state))),
            lb_registry,
            base_config: Arc::new(ArcSwap::new(Arc::new(initial_config))),
            discovered_services: Arc::new(ArcSwap::new(Arc::new(HashSet::new()))),
            rebuild_fail_count: Arc::new(AtomicU64::new(0)),
        })
    }

    /// 应用一份来自配置源的新配置(乐观更新,按以下三步顺序执行):
    /// 1. 通过 [`LoadBalancerRegistry::apply_policies`] 即时切换 LB 策略;
    /// 2. 替换 `base_config`;
    /// 3. 基于最新 base + 当前 discovered 重建 `state` 并原子发布。
    ///
    /// **失败语义**:
    /// - step 1 失败概率极低(仅在 cells 锁中毒时,业务上不会发生);
    /// - step 2 永不失败(`ArcSwap::store` 是纯指针替换);
    /// - step 3 若失败(例如新路由存在冲突),保留旧 `state` 不变,记录错误日志
    ///   并自增 [`rebuild_fail_count`](Self::rebuild_fail_count)。
    ///
    /// **不一致窗口**:step 3 失败时,base_config 已是新值,LB 策略已是新值,
    /// 但 state 仍是旧 routes。这意味着:
    /// - 路由匹配用旧 routes(服务不中断)
    /// - 但内部配置已是新值
    /// - 下次变更会基于已损坏的 base_config 重建,需用户改对后重试
    ///
    /// 在生产中 rebuild 失败是极端情况(仅路由冲突),接受这种乐观语义
    /// 优于引入"提交-回滚"机制(后者需 LB 策略也有回滚能力,复杂度大)。
    pub async fn apply_dynamic(&self, config: DynamicConfig) {
        // 1. LB 策略即时热切换(即策略 store 前会先在锁内完成 cells 驱逐,
        //    详见 LoadBalancerRegistry::apply_policies,语义为即时生效)
        let new_policies: HashMap<String, String> = config
            .services
            .iter()
            .map(|(k, v)| (k.clone(), v.lb_policy.clone()))
            .collect();
        self.lb_registry.apply_policies(new_policies).await;

        // 2. 更新基线配置,作为后续 rebuild_state 的输入
        self.base_config.store(Arc::new(config));

        // 3. 与当前 discovered 集合合并重建路由 / 插件
        self.rebuild_state();
    }

    /// **全量替换** 服务发现衍生的服务名集合(非增量添加)。
    ///
    /// 命名刻意为 `replace_*`,以与"添加 / 追加"概念区分:
    /// 每次调用都把 [`discovered_services`](Self::discovered_services) 重置为传入的全量集合。
    ///
    /// 与 [`apply_dynamic`](Self::apply_dynamic) 相互独立:
    /// 二者共享 `base_config` 与 `discovered_services`,通过 `rebuild_state` 合并,
    /// 因此配置侧改路由和服务发现新增服务不会相互覆盖。
    ///
    /// 接口故意设计为 async 与 [`apply_dynamic`](Self::apply_dynamic) 对称,
    /// 方便调用方在 select! 中统一处理。
    pub async fn replace_discovered_services(&self, services: HashSet<String>) {
        self.discovered_services.store(Arc::new(services));
        self.rebuild_state();
    }

    /// 读取 [`rebuild_state`] 失败累计次数。仅作可观测性。
    pub fn rebuild_fail_count(&self) -> u64 {
        self.rebuild_fail_count.load(Ordering::Relaxed)
    }

    /// 基于当前 `base_config` 与 `discovered_services` 合并重建 [`GatewayState`]。
    ///
    /// 合并规则见 [`merge_routes`]。失败时保留旧 `state` 不变,记录日志并自增
    /// [`rebuild_fail_count`](Self::rebuild_fail_count)。
    fn rebuild_state(&self) {
        let base = self.base_config.load_full();
        let discovered = self.discovered_services.load_full();

        let merged_routes = merge_routes(&base.routes, &discovered);
        let merged_count = merged_routes.len();

        let new_registry = match RouteRegistry::new(merged_routes) {
            Ok(reg) => reg,
            Err(e) => {
                let prev = self.rebuild_fail_count.fetch_add(1, Ordering::Relaxed);
                log::error!(
                    "重建 RouteRegistry 失败(保留旧状态,累计失败次数: {} -> {}):{:?}",
                    prev,
                    prev + 1,
                    e
                );
                return;
            }
        };

        let new_cache = build_plugin_cache(&new_registry, &base.global_plugins);

        self.state.store(Arc::new(GatewayState {
            route_registry: Arc::new(new_registry),
            plugin_cache: Arc::new(new_cache),
        }));

        log::info!(
            "网关状态已原子热更新:合并后路由总数 {} (base 显式 {} 条,discovered 服务 {} 个,部分可能被显式 URI 抑制)",
            merged_count,
            base.routes.len(),
            discovered.len()
        );
    }
}

/// 构造初始 [`GatewayState`]。仅用于 [`Gateway::new`] 里的一次性初始化,
/// 后续更新一律走 [`Gateway::rebuild_state`],二者共用 [`merge_routes`],杜绝逻辑漂移。
fn build_state(base: &DynamicConfig, discovered: &HashSet<String>) -> Result<GatewayState> {
    let merged_routes = merge_routes(&base.routes, discovered);
    let registry = RouteRegistry::new(merged_routes)?;
    let cache = build_plugin_cache(&registry, &base.global_plugins);
    Ok(GatewayState {
        route_registry: Arc::new(registry),
        plugin_cache: Arc::new(cache),
    })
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ====================== merge_routes 单测 ======================

    fn route(id: &str, uri: &str) -> RouteDefinition {
        RouteDefinition {
            id: id.to_string(),
            uri: uri.to_string(),
            predicates: vec![],
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
        }
    }

    #[test]
    fn test_merge_routes_empty_discovered_keeps_base() {
        let base = vec![route("a", "lb://svc-a"), route("b", "http://x")];
        let merged = merge_routes(&base, &HashSet::new());
        assert_eq!(merged.len(), 2, "discovered 为空时,merge 长度等于 base");
        assert_eq!(merged[0].id, "a");
        assert_eq!(merged[1].id, "b");
    }

    #[test]
    fn test_merge_routes_explicit_uri_blocks_dynamic_fallback() {
        // 显式路由 lb://svc-a 应抑制 discovered 里 svc-a 的兜底
        let base = vec![route("explicit-a", "lb://svc-a")];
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
        let base: Vec<RouteDefinition> = vec![];
        let mut discovered = HashSet::new();
        discovered.insert("user-svc".to_string());

        let merged = merge_routes(&base, &discovered);
        assert_eq!(merged.len(), 1);
        let r = &merged[0];
        assert_eq!(r.id, "dynamic-user-svc-route");
        assert_eq!(r.uri, "lb://user-svc");
        assert_eq!(r.strip_prefix, Some(1));
    }

    // ====================== Gateway rebuild 失败计数 单测 ======================

    /// 构造一个故意带重复 id 的 routes,RouteRegistry::new 会失败
    fn dup_id_config() -> DynamicConfig {
        DynamicConfig {
            routes: vec![route("dup", "lb://a"), route("dup", "lb://b")],
            global_plugins: vec![],
            services: HashMap::new(),
        }
    }

    #[tokio::test]
    async fn test_apply_dynamic_failure_increments_rebuild_fail_count() {
        use crate::engine::Gateway;

        // 构造一个会失败 rebuild 的"重复路由"配置
        let bad = dup_id_config();

        // 构造一个无服务的最小可用 LB registry
        use galax_lb::LoadBalancerRegistry;
        let lb = Arc::new(LoadBalancerRegistry::new(
            Arc::new(galax_discovery::StaticDiscoveryClient::new(std::collections::HashMap::new())) as Arc<dyn galax_discovery::DiscoveryClient>,
            HashMap::new(),
        ));

        // 用正常空 config 启动 Gateway
        let empty = DynamicConfig::default();
        let gw = Gateway::new(lb, empty).expect("init ok");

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
    async fn test_replace_discovered_services_is_full_replacement() {
        use crate::engine::Gateway;
        use galax_lb::LoadBalancerRegistry;

        let lb = Arc::new(LoadBalancerRegistry::new(
            Arc::new(galax_discovery::StaticDiscoveryClient::new(std::collections::HashMap::new())) as Arc<dyn galax_discovery::DiscoveryClient>,
            HashMap::new(),
        ));
        let gw = Gateway::new(lb, DynamicConfig::default()).expect("init ok");

        // 第一次:加 svc-a, svc-b
        let mut s1 = HashSet::new();
        s1.insert("svc-a".to_string());
        s1.insert("svc-b".to_string());
        gw.replace_discovered_services(s1).await;
        let state1 = gw.state.load();
        let ids1: HashSet<String> = state1.route_registry.get_routes().keys().cloned().collect();
        assert!(ids1.contains("dynamic-svc-a-route"));
        assert!(ids1.contains("dynamic-svc-b-route"));
        assert_eq!(ids1.len(), 2);

        // 第二次:全量替换为只剩 svc-c,旧的兜底路由应消失
        let mut s2 = HashSet::new();
        s2.insert("svc-c".to_string());
        gw.replace_discovered_services(s2).await;
        let state2 = gw.state.load();
        let ids2: HashSet<String> = state2.route_registry.get_routes().keys().cloned().collect();
        assert!(ids2.contains("dynamic-svc-c-route"));
        assert!(!ids2.contains("dynamic-svc-a-route"), "全量替换应清除旧兜底");
        assert!(!ids2.contains("dynamic-svc-b-route"), "全量替换应清除旧兜底");
        assert_eq!(ids2.len(), 1);
    }
}
