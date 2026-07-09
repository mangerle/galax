use crate::predicates::Predicates;
use serde::{Deserialize, Serialize};

/// 插件配置定义，代表网关插件的结构化参数。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginDefinition {
    /// 插件名称，例如 "StripPrefix"
    pub name: String,
    /// 插件参数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
    /// 优先级，数值越小越先执行。
    /// 全局插件可以默认为 -100，路由插件默认为 0。
    #[serde(default)]
    pub order: i32,
}

/// 连接与超时细粒度配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimeoutConfig {
    /// 建立 TCP 连接超时（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect: Option<u64>,
    /// 读响应超时（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read: Option<u64>,
    /// 写上游超时（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write: Option<u64>,
    /// 空闲连接池清理超时（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<u64>,
}

/// 路由定义，对应配置文件中的静态或动态路由配置结构。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteDefinition {
    /// 路由唯一标识
    pub id: String,
    /// 路由目标 URI，例如 "lb://user-service" 或 "https://api.example.com"
    pub uri: String,
    /// 路由断言集合(路径/方法/请求头),各维度按各自语义匹配,详见 [`Predicates`]。
    /// 省略时表示不约束任何维度。
    #[serde(default)]
    pub predicates: Predicates,
    /// 结构化插件配置列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginDefinition>,
    /// 裁剪前 N 个路径前缀分段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_prefix: Option<usize>,
    /// 精确裁剪第 N 个路径前缀分段 (1-indexed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strip_index: Option<usize>,
    /// 路由级连接与超时细粒度配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutConfig>,
}

impl RouteDefinition {
    /// 创建一个新的便捷路由定义，默认断言为空，插件列表为空，超时与前缀裁剪配置为空。
    pub fn new(id: impl Into<String>, uri: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            uri: uri.into(),
            predicates: Predicates::default(),
            plugins: vec![],
            strip_prefix: None,
            strip_index: None,
            timeout: None,
        }
    }
}

/// 目标后端服务类型及协议配置
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpstreamTarget {
    /// 负载均衡模式（HTTP），例如 `lb://user-service` 或 `lbs://user-service`
    LoadBalance { service_name: String, is_tls: bool },
    /// 静态主机直连模式（HTTP），例如 `http://127.0.0.1:8080` 或 `https://example.com`
    Direct { host: String, is_tls: bool },
    /// 负载均衡模式（WebSocket），例如 `lb:ws://chat-service` 或 `lb:wss://chat-service`
    LoadBalanceWs { service_name: String, is_tls: bool },
    /// 静态主机直连模式（WebSocket），例如 `ws://127.0.0.1:8081` 或 `wss://chat.example.com`
    DirectWs { host: String, is_tls: bool },
}
impl UpstreamTarget {
    /// 从 URI 字符串解析目标类型与 TLS 配置
    pub fn parse(uri: &str) -> Self {
        if let Some(service_name) = uri.strip_prefix("lb:ws://") {
            Self::LoadBalanceWs {
                service_name: service_name.to_string(),
                is_tls: false,
            }
        } else if let Some(service_name) = uri.strip_prefix("lb:wss://") {
            Self::LoadBalanceWs {
                service_name: service_name.to_string(),
                is_tls: true,
            }
        } else if let Some(service_name) = uri.strip_prefix("lb://") {
            Self::LoadBalance {
                service_name: service_name.to_string(),
                is_tls: false,
            }
        } else if let Some(service_name) = uri.strip_prefix("lbs://") {
            Self::LoadBalance {
                service_name: service_name.to_string(),
                is_tls: true,
            }
        } else if let Some(host) = uri.strip_prefix("ws://") {
            Self::DirectWs {
                host: host.to_string(),
                is_tls: false,
            }
        } else if let Some(host) = uri.strip_prefix("wss://") {
            Self::DirectWs {
                host: host.to_string(),
                is_tls: true,
            }
        } else if let Some(host) = uri.strip_prefix("https://") {
            Self::Direct {
                host: host.to_string(),
                is_tls: true,
            }
        } else {
            // 兜底为普通 http:// 直连
            let host = uri.trim_start_matches("http://").to_string();
            Self::Direct {
                host,
                is_tls: false,
            }
        }
    }

    /// 获取是否为 TLS 加密模式
    pub fn is_tls(&self) -> bool {
        match self {
            Self::LoadBalance { is_tls, .. } => *is_tls,
            Self::Direct { is_tls, .. } => *is_tls,
            Self::LoadBalanceWs { is_tls, .. } => *is_tls,
            Self::DirectWs { is_tls, .. } => *is_tls,
        }
    }

    /// 获取是否为负载均衡服务自发现模式
    pub fn is_lb(&self) -> bool {
        matches!(self, Self::LoadBalance { .. } | Self::LoadBalanceWs { .. })
    }

    /// 获取是否为 WebSocket 协议模式
    pub fn is_ws(&self) -> bool {
        matches!(self, Self::LoadBalanceWs { .. } | Self::DirectWs { .. })
    }
}

/// 运行时路由实体。
#[derive(Debug, Clone)]
pub struct Route {
    pub id: String,
    pub uri: String,
    pub predicates: Predicates,
    pub plugins: Vec<PluginDefinition>,
    pub strip_prefix: Option<usize>,
    pub strip_index: Option<usize>,
    pub timeout: Option<TimeoutConfig>,
    pub target: UpstreamTarget,
}

impl From<RouteDefinition> for Route {
    fn from(def: RouteDefinition) -> Self {
        let target = UpstreamTarget::parse(&def.uri);
        // 配置态断言即运行态:正则在反序列化时已由 RegexSpec 预编译,
        // 路由构建无需额外编译阶段,也不可失败。
        Route {
            id: def.id,
            uri: def.uri,
            predicates: def.predicates,
            plugins: def.plugins,
            strip_prefix: def.strip_prefix,
            strip_index: def.strip_index,
            timeout: def.timeout,
            target,
        }
    }
}
