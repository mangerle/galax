use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use arc_swap::ArcSwap;
use parking_lot::RwLock;
use tokio_util::sync::CancellationToken;

use galax_common::{DiscoveryConfig, TimeoutConfig};
use galax_config::DynamicConfig;
use galax_lb::LoadBalancerRegistry;
use galax_router::RouteRegistry;

use crate::proxy::timeout::GlobalTimeouts;

mod builder;
mod coordinator;
mod mcp;

#[cfg(test)]
mod tests;

pub use builder::{PluginCache, PluginChain, build_plugin_cache, collect_active_plugin_keys};
pub use mcp::run_mcp_refresh_loop;

/// 轻量化数据面代理引擎，实现 Pingora 的 [`pingora::proxy::ProxyHttp`] trait。
///
/// # 设计原理（Why）
/// 仅持有请求热路径所需的只读/并发安全句柄，不携带任何控制面状态、配置锁或缓存表，
/// 使 Pingora 工作线程克隆并持有的数据面对象保持极简与职责单一。
#[derive(Clone)]
pub struct ProxyEngine {
    pub state: Arc<ArcSwap<GatewayState>>,
    pub lb_registry: Arc<LoadBalancerRegistry>,
    pub session_registry: Arc<galax_mcp::SessionRegistry>,
    pub(crate) base_config: Arc<ArcSwap<DynamicConfig>>,
    pub(crate) global_timeouts: GlobalTimeouts,
    pub(crate) dns_cache: mini_moka::sync::Cache<String, crate::proxy::peer::DnsCacheEntry>,
    pub(crate) shutdown: CancellationToken,
}

impl ProxyEngine {
    /// 获取网关根停机取消令牌的克隆句柄。
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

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
    pub(super) discovered_services: Arc<ArcSwap<HashSet<String>>>,

    /// 上次全量同步发现源时的配置快照(内容级 diff 用)。
    pub(super) last_synced_discovery: Arc<parking_lot::Mutex<Option<Vec<DiscoveryConfig>>>>,

    /// 串行化 (base_config, discovered_services, state) 的「读-建-写」临界区
    pub(crate) state_mutex: Arc<tokio::sync::Mutex<()>>,

    /// 重建失败的累计次数
    pub(super) rebuild_fail_count: Arc<AtomicU64>,

    /// 全局上游超时基线(connect/read/write/idle + TCP keepalive)
    pub(crate) global_timeouts: GlobalTimeouts,

    /// 网关就绪标志
    ready: Arc<AtomicBool>,

    /// 动态配置
    pub config_store: Arc<RwLock<Option<Arc<dyn galax_config::ConfigStore>>>>,

    /// 配置仓库就绪通知
    pub config_store_notify: Arc<tokio::sync::Notify>,

    /// 静态配置的默认证书路径 (cert_path, key_path)
    pub(super) default_cert_paths: Option<(String, String)>,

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

    /// 构造仅包含数据面热路径句柄的轻量化 [`ProxyEngine`]。
    pub fn proxy_engine(&self) -> ProxyEngine {
        ProxyEngine {
            state: self.state.clone(),
            lb_registry: self.lb_registry.clone(),
            session_registry: self.session_registry.clone(),
            base_config: self.base_config.clone(),
            global_timeouts: self.global_timeouts.clone(),
            dns_cache: self.dns_cache.clone(),
            shutdown: self.shutdown.clone(),
        }
    }

    /// 触发全网关优雅停机（取消根停机令牌并清理 SSE 会话）。
    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.session_registry.shutdown();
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
