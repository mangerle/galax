//! 动态配置源规格模型。

use galax_model::SecretString;
use galax_model::secret::mask_mysql_url;
use serde::{Deserialize, Serialize};

/// 轮询型配置源调度策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollPolicyConfig {
    /// 轮询间隔（毫秒），默认 1000，允许范围 100..=3600000。
    #[serde(default = "PollPolicyConfig::default_interval_ms")]
    pub interval_ms: u64,
    /// 随机抖动上限（毫秒），默认 200，必须不大于 `interval_ms`。
    #[serde(default = "PollPolicyConfig::default_jitter_ms")]
    pub jitter_ms: u64,
}

impl PollPolicyConfig {
    /// 默认轮询间隔（毫秒）。
    pub const fn default_interval_ms() -> u64 {
        1000
    }

    /// 默认随机抖动上限（毫秒）。
    pub const fn default_jitter_ms() -> u64 {
        200
    }
}

impl Default for PollPolicyConfig {
    fn default() -> Self {
        Self {
            interval_ms: Self::default_interval_ms(),
            jitter_ms: Self::default_jitter_ms(),
        }
    }
}

/// 动态配置源的静态描述:告诉网关「去哪里拉动态配置」。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum DynamicConfigSpec {
    /// 基于本地单文件的配置源。
    File {
        /// 完整配置 YAML 的物理路径
        path: String,
    },
    /// 基于 MySQL 数据库的动态配置源。
    Mysql {
        /// sqlx 连接串,例如 "mysql://root:secret@127.0.0.1:3306/galax"
        url: String,
        /// 可选 TLS SNI 服务器名覆盖，便于代理或自定义证书域名场景开启 MySQL TLS 校验。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tls_sni_servername: Option<String>,
        /// 配置版本轮询调度策略。
        #[serde(default)]
        poll: PollPolicyConfig,
    },
    /// 基于 Nacos 配置中心的动态配置源。
    Nacos {
        /// Nacos 服务器地址,例如 "127.0.0.1:8848"
        server_addr: String,
        /// 命名空间 ID,可选
        namespace: Option<String>,
        /// 配置分组,可选,默认 DEFAULT_GROUP
        group: Option<String>,
        /// 配置 dataId,例如 "gateway-dynamic.yaml"
        data_id: String,
        /// 认证用户名,可选
        username: Option<String>,
        /// 认证密码,可选
        password: Option<SecretString>,
    },
    /// 基于 etcd v3 集群的动态配置源。
    Etcd {
        /// etcd 服务端地址列表，例如 `["http://127.0.0.1:2379"]`；HTTPS 端点按系统根证书校验
        endpoints: Vec<String>,
        /// 完整动态配置 YAML 对应的 key，例如 `/galax/dynamic-config`
        key: String,
        /// 认证用户名，可选；与 password 必须成对配置
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        /// 认证密码，可选
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<SecretString>,
    },
    /// 基于 Kubernetes Gateway API (`gateway.networking.k8s.io/v1`) 的单二进制直连配置源。
    ///
    /// 直接从 K8s API Server 同步 `Gateway` 与 `HTTPRoute` 资源并编译为 Galax [`DynamicConfig`]，
    /// 无需独立的 xDS Controller 或外部数据库；默认自动注入对应的 Kubernetes EndpointSlice 发现源。
    Kubernetes {
        /// 监听的命名空间；省略时监听全集群
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        /// 目标 GatewayClass 名称，默认 "galax"
        #[serde(default = "DynamicConfigSpec::default_k8s_gateway_class")]
        gateway_class_name: String,
        /// 可选精确过滤单个 Gateway 名称
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway_name: Option<String>,
        /// K8s API Server 地址；省略时自动读取 In-Cluster 环境变量
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_server: Option<String>,
        /// Bearer Token；省略时自动读取 ServiceAccount Token 文件
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer_token: Option<SecretString>,
        /// CA 根证书路径；省略时自动尝试读取 ServiceAccount CA 证书
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_cert_path: Option<String>,
        /// 是否跳过 TLS 证书校验（仅建议用于本地测试环境，默认 false）
        #[serde(default)]
        insecure_skip_tls_verify: bool,
        /// 是否自动注册对应的 Kubernetes EndpointSlice 服务发现源（默认 true）
        #[serde(default = "DynamicConfigSpec::default_true")]
        auto_register_discovery: bool,
        /// 轮询同步调度策略
        #[serde(default)]
        poll: PollPolicyConfig,
    },
}

impl DynamicConfigSpec {
    fn default_k8s_gateway_class() -> String {
        "galax".to_string()
    }

    fn default_true() -> bool {
        true
    }
    /// 返回用于系统信息展示的动态配置源类型与不含凭据的定位信息。
    ///
    /// 将脱敏展示逻辑收敛在配置源规格定义旁，避免 `galax-common` 等基础层为了展示
    /// 信息而反向依赖完整配置后端模块。
    pub fn display_info(&self) -> (String, String) {
        match self {
            Self::File { path } => ("File".to_string(), path.clone()),
            Self::Nacos {
                server_addr,
                data_id,
                ..
            } => (
                "Nacos".to_string(),
                format!("{server_addr} (data_id={data_id})"),
            ),
            Self::Mysql { url, .. } => ("Mysql".to_string(), mask_mysql_url(url)),
            Self::Etcd { endpoints, key, .. } => (
                "Etcd".to_string(),
                format!("{} (key={})", endpoints.join(","), key),
            ),
            Self::Kubernetes {
                namespace,
                gateway_class_name,
                gateway_name,
                ..
            } => (
                "Kubernetes".to_string(),
                format!(
                    "namespace={}, class={}, gateway={}",
                    namespace.as_deref().unwrap_or("*"),
                    gateway_class_name,
                    gateway_name.as_deref().unwrap_or("*")
                ),
            ),
        }
    }
}

impl std::fmt::Debug for DynamicConfigSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { path } => f.debug_struct("File").field("path", path).finish(),
            Self::Mysql {
                url,
                tls_sni_servername,
                poll,
            } => f
                .debug_struct("Mysql")
                .field("url", &galax_model::secret::mask_mysql_url(url))
                .field("tls_sni_servername", tls_sni_servername)
                .field("poll", poll)
                .finish(),
            Self::Nacos {
                server_addr,
                namespace,
                group,
                data_id,
                username,
                password: _,
            } => f
                .debug_struct("Nacos")
                .field("server_addr", server_addr)
                .field("namespace", namespace)
                .field("group", group)
                .field("data_id", data_id)
                .field("username", username)
                .field("password", &"******")
                .finish(),
            Self::Etcd {
                endpoints,
                key,
                username,
                password: _,
            } => f
                .debug_struct("Etcd")
                .field("endpoints", endpoints)
                .field("key", key)
                .field("username", username)
                .field("password", &"******")
                .finish(),
            Self::Kubernetes {
                namespace,
                gateway_class_name,
                gateway_name,
                api_server,
                bearer_token: _,
                ca_cert_path,
                insecure_skip_tls_verify,
                auto_register_discovery,
                poll,
            } => f
                .debug_struct("Kubernetes")
                .field("namespace", namespace)
                .field("gateway_class_name", gateway_class_name)
                .field("gateway_name", gateway_name)
                .field("api_server", api_server)
                .field("bearer_token", &"******")
                .field("ca_cert_path", ca_cert_path)
                .field("insecure_skip_tls_verify", insecure_skip_tls_verify)
                .field("auto_register_discovery", auto_register_discovery)
                .field("poll", poll)
                .finish(),
        }
    }
}
