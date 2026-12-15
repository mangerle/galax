use std::sync::Arc;
use std::time::Instant;

use crate::admin::{AdminStore, AuditLogStore, LoginLimitStore, NodeRegistryStore, UserStore};
use crate::application::{
    CertificateApplication, DiscoveryApplication, DomainApplication, McpApplication,
    PluginApplication, RouteApplication, ServiceApplication, UserApplication,
};
use galax_config::ConfigRuntime;
use galax_console_contracts::{PluginCatalog, RuntimeView, SystemInfo, SystemMetrics};
use jsonwebtoken::{DecodingKey, EncodingKey, Validation};
use parking_lot::Mutex;
use tokio::sync::Semaphore;

mod metrics;
mod server;

pub use metrics::ConsoleMetrics;
pub use server::{
    ConsoleServeConfig, LocalNodeIdentity, StandaloneConsoleConfig, run_standalone_console,
    serve_console,
};

/// 控制台运行模式（用于前端判断是否展示跨节点选择器）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsoleMode {
    /// 嵌入网关进程内，仅能查询本节点运行态
    Embedded,
    /// 独立控制台进程，可查询节点注册表中的多个节点并聚合
    Standalone,
}

/// 控制台全局状态
pub struct AppState {
    pub config_store: Arc<dyn ConfigRuntime>,
    pub(crate) user_store: Arc<dyn UserStore>,
    pub(crate) login_limit_store: Arc<dyn LoginLimitStore>,
    pub(crate) audit_store: Arc<dyn AuditLogStore>,
    pub(crate) node_store: Arc<dyn NodeRegistryStore>,
    pub(crate) runtime_view: Arc<dyn RuntimeView>,
    /// 控制台本地静态配置快照（用于节点系统信息不可用时的兜底展示）
    pub system_info: Arc<SystemInfo>,
    /// 控制台实例级指标集合
    pub(crate) metrics: Arc<ConsoleMetrics>,
    /// 预构建的 JWT 签名密钥（启动期初始化校验，避免请求热路径重复构建）
    pub(crate) jwt_encoding_key: EncodingKey,
    /// 预构建的 JWT 验签密钥
    pub(crate) jwt_decoding_key: DecodingKey,
    /// 预构建的 JWT 校验规则（锁定 HS256、强制 nbf 与 exp/sub，避免每次请求重复堆分配）
    pub(crate) jwt_validation: Validation,
    /// 首次初始化并发闸(限制 setup/init 并发,缓解 argon2 哈希 DoS)
    pub(crate) setup_semaphore: Arc<Semaphore>,
    /// 监控指标短时快照缓存(1 秒级 TTL，避免多客户端高频轮询放大重复采集开销)
    pub(crate) metrics_cache: Mutex<Option<(Instant, Arc<SystemMetrics>)>>,
    /// 节点内部接口与心跳共享令牌
    pub(crate) node_token: String,
    /// 宿主注入的插件校验与元数据能力
    plugin_catalog: Arc<dyn PluginCatalog>,
    /// 控制台运行模式
    pub(crate) console_mode: ConsoleMode,
    service_app: ServiceApplication,
    discovery_app: DiscoveryApplication,
    mcp_app: McpApplication,
    certificate_app: CertificateApplication,
    route_app: RouteApplication,
    domain_app: DomainApplication,
    plugin_app: PluginApplication,
    user_app: UserApplication,
}

/// 构造 [`AppState`] 所需参数集合。
pub(crate) struct AppStateInit {
    pub(crate) config_store: Arc<dyn ConfigRuntime>,
    pub(crate) admin_store: Arc<dyn AdminStore>,
    pub(crate) runtime_view: Arc<dyn RuntimeView>,
    pub(crate) system_info: Arc<SystemInfo>,
    pub(crate) metrics: Arc<ConsoleMetrics>,
    pub(crate) jwt_encoding_key: EncodingKey,
    pub(crate) jwt_decoding_key: DecodingKey,
    pub(crate) jwt_validation: Validation,
    pub(crate) node_token: String,
    pub(crate) plugin_catalog: Arc<dyn PluginCatalog>,
    pub(crate) console_mode: ConsoleMode,
}

impl AppState {
    /// 启动期一次性初始化全局状态与全部应用服务实例，避免每个 HTTP 请求重复 clone Arc 构造句柄。
    pub(crate) fn new(init: AppStateInit) -> Self {
        let service_app =
            ServiceApplication::new(init.runtime_view.clone(), init.config_store.clone());
        let discovery_app =
            DiscoveryApplication::new(init.runtime_view.clone(), init.config_store.clone());
        let mcp_app = McpApplication::new(init.runtime_view.clone(), init.config_store.clone());
        let certificate_app = CertificateApplication::new(init.config_store.clone());
        let route_app =
            RouteApplication::new(init.config_store.clone(), init.plugin_catalog.clone());
        let domain_app = DomainApplication::new(init.config_store.clone());
        let plugin_app =
            PluginApplication::new(init.config_store.clone(), init.plugin_catalog.clone());
        let user_store: Arc<dyn UserStore> = init.admin_store.clone();
        let login_limit_store: Arc<dyn LoginLimitStore> = init.admin_store.clone();
        let audit_store: Arc<dyn AuditLogStore> = init.admin_store.clone();
        let node_store: Arc<dyn NodeRegistryStore> = init.admin_store.clone();
        let user_app = UserApplication::new(user_store.clone());
        Self {
            config_store: init.config_store,
            user_store,
            login_limit_store,
            audit_store,
            node_store,
            runtime_view: init.runtime_view,
            system_info: init.system_info,
            metrics: init.metrics,
            jwt_encoding_key: init.jwt_encoding_key,
            jwt_decoding_key: init.jwt_decoding_key,
            jwt_validation: init.jwt_validation,
            setup_semaphore: Arc::new(Semaphore::new(1)),
            metrics_cache: Mutex::new(None),
            node_token: init.node_token,
            plugin_catalog: init.plugin_catalog,
            console_mode: init.console_mode,
            service_app,
            discovery_app,
            mcp_app,
            certificate_app,
            route_app,
            domain_app,
            plugin_app,
            user_app,
        }
    }

    /// 读取配置仓库装饰器维护的权威共享快照（零拷贝）。
    pub(crate) fn load_config_cached(&self) -> Arc<galax_model::DynamicConfig> {
        crate::application::load_config_snapshot(&self.config_store)
    }

    pub(crate) fn runtime_view(&self) -> &Arc<dyn RuntimeView> {
        &self.runtime_view
    }

    /// 借用宿主注入的插件能力。
    pub(crate) fn plugin_catalog(&self) -> &Arc<dyn PluginCatalog> {
        &self.plugin_catalog
    }

    /// 借用服务视图应用层实例。
    pub(crate) fn service_app(&self) -> &ServiceApplication {
        &self.service_app
    }

    /// 借用服务发现源应用层实例。
    pub(crate) fn discovery_app(&self) -> &DiscoveryApplication {
        &self.discovery_app
    }

    /// 借用 MCP 服务配置应用层实例。
    pub(crate) fn mcp_app(&self) -> &McpApplication {
        &self.mcp_app
    }

    /// 借用证书配置应用层实例。
    pub(crate) fn certificate_app(&self) -> &CertificateApplication {
        &self.certificate_app
    }

    /// 借用路由配置应用层实例。
    pub(crate) fn route_app(&self) -> &RouteApplication {
        &self.route_app
    }

    /// 借用域名配置应用层实例。
    pub(crate) fn domain_app(&self) -> &DomainApplication {
        &self.domain_app
    }

    /// 借用全局插件配置应用层实例。
    pub(crate) fn plugin_app(&self) -> &PluginApplication {
        &self.plugin_app
    }

    /// 借用用户管理应用层实例。
    pub(crate) fn user_app(&self) -> &UserApplication {
        &self.user_app
    }
}

// 统一 API 响应包装
#[derive(serde::Serialize)]
pub struct ApiResponse<T> {
    pub code: u16,
    pub data: T,
    pub message: String,
}

impl<T> ApiResponse<T> {
    pub fn success(data: T) -> Self {
        Self {
            code: 200,
            data,
            message: "success".to_string(),
        }
    }
}
