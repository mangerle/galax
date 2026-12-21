use std::sync::Arc;

use crate::admin::AdminStore;
use crate::application::{
    AuditApplication, AuthApplication, CertificateApplication, DiscoveryApplication,
    DomainApplication, GrpcTranscodeApplication, McpApplication, NodeApplication,
    PluginApplication, RouteApplication, ServiceApplication, StaticSiteApplication,
    UserApplication,
};
use crate::runtime::NodeRuntimeClient;
use galax_common::SystemInfo;
use galax_config::{ConfigRuntime, ConfigView};
use galax_model::SecretString;
use jsonwebtoken::{DecodingKey, EncodingKey, Validation};
use tokio::sync::Semaphore;

mod bootstrap;
mod metrics;

pub use bootstrap::{StandaloneConsoleConfig, run_standalone_console};
pub use metrics::ConsoleMetrics;

/// 控制台全局状态
pub struct AppState {
    /// 只读配置视图，供处理器与列表查询消费共享快照
    pub config_view: Arc<dyn ConfigView>,
    pub(crate) runtime_client: Arc<NodeRuntimeClient>,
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
    /// 登录 Argon2 验签并发闸（防止高频多用户名登录打满阻塞线程池与 CPU）
    pub(crate) login_argon2_semaphore: Arc<Semaphore>,
    /// 实时流量透视 SSE 并发订阅闸（防止大量挂起长连接耗尽 FD 与数据面打点放大）
    pub(crate) tap_semaphore: Arc<Semaphore>,
    /// 节点内部接口与心跳共享令牌
    pub(crate) node_token: SecretString,
    service_app: ServiceApplication,
    discovery_app: DiscoveryApplication,
    mcp_app: McpApplication,
    grpc_transcode_app: GrpcTranscodeApplication,
    certificate_app: CertificateApplication,
    route_app: RouteApplication,
    static_site_app: StaticSiteApplication,
    domain_app: DomainApplication,
    plugin_app: PluginApplication,
    user_app: UserApplication,
    auth_app: AuthApplication,
    audit_app: AuditApplication,
    node_app: NodeApplication,
}

/// 构造 [`AppState`] 所需参数集合。
pub(crate) struct AppStateInit {
    pub(crate) config_store: Arc<dyn ConfigRuntime>,
    pub(crate) admin_store: Arc<dyn AdminStore>,
    pub(crate) runtime_client: Arc<NodeRuntimeClient>,
    pub(crate) system_info: Arc<SystemInfo>,
    pub(crate) metrics: Arc<ConsoleMetrics>,
    pub(crate) jwt_encoding_key: EncodingKey,
    pub(crate) jwt_decoding_key: DecodingKey,
    pub(crate) jwt_validation: Validation,
    pub(crate) node_token: SecretString,
}

impl AppState {
    /// 启动期一次性初始化全局状态与全部应用服务实例，避免每个 HTTP 请求重复 clone Arc 构造句柄。
    pub(crate) fn new(init: AppStateInit) -> Self {
        let config_view: Arc<dyn ConfigView> = init.config_store.clone();
        let service_app =
            ServiceApplication::new(init.runtime_client.clone(), init.config_store.clone());
        let discovery_app =
            DiscoveryApplication::new(init.runtime_client.clone(), init.config_store.clone());
        let mcp_app = McpApplication::new(init.runtime_client.clone(), init.config_store.clone());
        let grpc_transcode_app = GrpcTranscodeApplication::new(init.config_store.clone());
        let certificate_app = CertificateApplication::new(init.config_store.clone());
        let route_app = RouteApplication::new(init.config_store.clone());
        let static_site_app = StaticSiteApplication::new(init.config_store.clone());
        let domain_app = DomainApplication::new(init.config_store.clone());
        let plugin_app = PluginApplication::new(init.config_store.clone());
        let user_app = UserApplication::new(init.admin_store.clone());
        let auth_app = AuthApplication::new(init.admin_store.clone(), init.admin_store.clone());
        let audit_app = AuditApplication::new(init.admin_store.clone());
        let node_app = NodeApplication::new(init.admin_store);
        Self {
            config_view,
            runtime_client: init.runtime_client,
            system_info: init.system_info,
            metrics: init.metrics,
            jwt_encoding_key: init.jwt_encoding_key,
            jwt_decoding_key: init.jwt_decoding_key,
            jwt_validation: init.jwt_validation,
            setup_semaphore: Arc::new(Semaphore::new(1)),
            login_argon2_semaphore: Arc::new(Semaphore::new(8)),
            tap_semaphore: Arc::new(Semaphore::new(8)),
            node_token: init.node_token,
            service_app,
            discovery_app,
            mcp_app,
            grpc_transcode_app,
            certificate_app,
            route_app,
            static_site_app,
            domain_app,
            plugin_app,
            user_app,
            auth_app,
            audit_app,
            node_app,
        }
    }

    /// 读取配置仓库装饰器维护的权威共享快照（零拷贝）。
    pub(crate) fn load_config_cached(&self) -> Arc<galax_model::DynamicConfig> {
        self.config_view.snapshot()
    }

    pub(crate) fn runtime_client(&self) -> &Arc<NodeRuntimeClient> {
        &self.runtime_client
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

    /// 借用 gRPC 自动转码配置应用层实例。
    pub(crate) fn grpc_transcode_app(&self) -> &GrpcTranscodeApplication {
        &self.grpc_transcode_app
    }

    /// 借用证书配置应用层实例。
    pub(crate) fn certificate_app(&self) -> &CertificateApplication {
        &self.certificate_app
    }

    /// 借用路由配置应用层实例。
    pub(crate) fn route_app(&self) -> &RouteApplication {
        &self.route_app
    }

    /// 借用静态站点配置应用层实例。
    pub(crate) fn static_site_app(&self) -> &StaticSiteApplication {
        &self.static_site_app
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

    /// 借用认证与登录限流应用层实例。
    pub(crate) fn auth_app(&self) -> &AuthApplication {
        &self.auth_app
    }

    /// 借用审计日志应用层实例。
    pub(crate) fn audit_app(&self) -> &AuditApplication {
        &self.audit_app
    }

    /// 借用节点注册与心跳应用层实例。
    pub(crate) fn node_app(&self) -> &NodeApplication {
        &self.node_app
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
