use anyhow::{Result, bail};
use async_trait::async_trait;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use tokio::sync::watch;

// ==========================================
// 1. 基础配置 DTO 定义 (来自原 galax-router)
// ==========================================

/// 插件配置定义，代表网关插件 of 结构化参数。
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

/// TCP 保活探测机制配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct TcpKeepaliveConfig {
    /// 上游 TCP Keepalive 空闲探测时间（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle: Option<u64>,
    /// 上游 TCP Keepalive 探测间隔（秒）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    /// 上游 TCP Keepalive 最大探测失败次数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

/// 超时与连接池保活配置。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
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
    /// 上游 TCP Keepalive 保活检测配置
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcp_keepalive: Option<TcpKeepaliveConfig>,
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

/// 统一上游协议类型，数据面、控制台和 YAML 配置共享
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamProtocol {
    /// 常规 HTTP/1.1 协议 (序列化为 "http"，反序列化时通过别名支持 "http1")
    #[default]
    #[serde(rename = "http", alias = "http1")]
    Http,
    /// 高性能 HTTP/2 协议 (序列化为 "h2"，反序列化时通过别名支持 "http2")
    #[serde(rename = "h2", alias = "http2")]
    Http2,
    /// WebSocket 协议 (序列化为 "websocket", 反序列化时通过别名支持 "ws")
    #[serde(rename = "websocket", alias = "ws")]
    Websocket,
}

/// 目标后端服务类型及协议配置
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpstreamTarget {
    /// 负载均衡模式
    LoadBalance {
        service_name: String,
        is_tls: bool,
        protocol: UpstreamProtocol,
    },
    /// 静态主机直连模式
    Direct {
        host: String,
        is_tls: bool,
        protocol: UpstreamProtocol,
    },
}

impl UpstreamTarget {
    /// 从 URI 字符串解析目标类型、TLS 配置与协议类型
    pub fn parse(uri: &str) -> Self {
        // 1. 负载均衡模式解析 (lb://, lbs://, lb:h2c://, lb:h2://, lb:ws://, lb:wss://)
        if let Some(service_name) = uri.strip_prefix("lb:ws://") {
            Self::LoadBalance {
                service_name: service_name.to_string(),
                is_tls: false,
                protocol: UpstreamProtocol::Websocket,
            }
        } else if let Some(service_name) = uri.strip_prefix("lb:wss://") {
            Self::LoadBalance {
                service_name: service_name.to_string(),
                is_tls: true,
                protocol: UpstreamProtocol::Websocket,
            }
        } else if let Some(service_name) = uri.strip_prefix("lb:h2c://") {
            Self::LoadBalance {
                service_name: service_name.to_string(),
                is_tls: false,
                protocol: UpstreamProtocol::Http2,
            }
        } else if let Some(service_name) = uri.strip_prefix("lb:h2://") {
            Self::LoadBalance {
                service_name: service_name.to_string(),
                is_tls: true,
                protocol: UpstreamProtocol::Http2,
            }
        } else if let Some(service_name) = uri.strip_prefix("lb://") {
            Self::LoadBalance {
                service_name: service_name.to_string(),
                is_tls: false,
                protocol: UpstreamProtocol::Http,
            }
        } else if let Some(service_name) = uri.strip_prefix("lbs://") {
            Self::LoadBalance {
                service_name: service_name.to_string(),
                is_tls: true,
                protocol: UpstreamProtocol::Http,
            }
        }
        // 2. 静态主机直连模式解析 (http://, https://, h2c://, h2://, ws://, wss://)
        else if let Some(host) = uri.strip_prefix("ws://") {
            Self::Direct {
                host: host.to_string(),
                is_tls: false,
                protocol: UpstreamProtocol::Websocket,
            }
        } else if let Some(host) = uri.strip_prefix("wss://") {
            Self::Direct {
                host: host.to_string(),
                is_tls: true,
                protocol: UpstreamProtocol::Websocket,
            }
        } else if let Some(host) = uri.strip_prefix("h2c://") {
            Self::Direct {
                host: host.to_string(),
                is_tls: false,
                protocol: UpstreamProtocol::Http2,
            }
        } else if let Some(host) = uri.strip_prefix("h2://") {
            Self::Direct {
                host: host.to_string(),
                is_tls: true,
                protocol: UpstreamProtocol::Http2,
            }
        } else if let Some(host) = uri.strip_prefix("https://") {
            Self::Direct {
                host: host.to_string(),
                is_tls: true,
                protocol: UpstreamProtocol::Http,
            }
        } else {
            // 兜底为普通 http:// 直连
            let host = uri.strip_prefix("http://").unwrap_or(uri).to_string();
            Self::Direct {
                host,
                is_tls: false,
                protocol: UpstreamProtocol::Http,
            }
        }
    }

    /// 获取是否为 TLS 加密模式
    pub fn is_tls(&self) -> bool {
        match self {
            Self::LoadBalance { is_tls, .. } | Self::Direct { is_tls, .. } => *is_tls,
        }
    }

    /// 获取是否为负载均衡服务自发现模式
    pub fn is_lb(&self) -> bool {
        matches!(self, Self::LoadBalance { .. })
    }

    /// 获取是否为 WebSocket 协议模式
    pub fn is_ws(&self) -> bool {
        match self {
            Self::LoadBalance { protocol, .. } | Self::Direct { protocol, .. } => {
                *protocol == UpstreamProtocol::Websocket
            }
        }
    }
}

// ==========================================
// 2. 断言定义 (来自原 galax-router/predicates)
// ==========================================

/// 路由断言集合,对应 YAML 中 `predicates` 段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Predicates {
    /// 路径模式列表,例如 `["/api/v1/**", "/api/v2/**"]`,多条 OR。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<Vec<String>>,
    /// HTTP 方法列表,例如 `["GET", "POST"]`,多条 OR,大小写不敏感。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<Vec<String>>,
    /// 请求头匹配映射,键为请求头名,值为匹配规则;多个键值对 AND。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<HashMap<String, HeaderMatch>>,
    /// 域名匹配列表，例如 `["api.example.com", "*.example.com"]`，多条 OR。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<Vec<String>>,
}

/// 预编译的正则表达式。
#[derive(Debug, Clone)]
pub struct RegexSpec {
    /// 原始正则字符串(用于序列化回写与诊断信息)
    pattern: String,
    /// 已编译的正则
    re: Regex,
}

impl RegexSpec {
    /// 用正则字符串构造,非法时返回错误。供测试与编程式构造使用。
    pub fn new(pattern: &str) -> Result<Self> {
        let re = Regex::new(pattern)
            .map_err(|e| anyhow::anyhow!("请求头正则编译失败 [{}]: {}", pattern, e))?;
        Ok(Self {
            pattern: pattern.to_string(),
            re,
        })
    }

    /// 判断是否匹配。
    pub fn is_match(&self, actual: &str) -> bool {
        self.re.is_match(actual)
    }
}

impl Serialize for RegexSpec {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.pattern)
    }
}

impl<'de> Deserialize<'de> for RegexSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let pattern = String::deserialize(deserializer)?;
        let re = Regex::new(&pattern).map_err(|e| {
            serde::de::Error::custom(format!("请求头正则编译失败 [{}]: {}", pattern, e))
        })?;
        Ok(Self { pattern, re })
    }
}

/// 单个请求头的值匹配规则。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "match", content = "value", rename_all = "lowercase")]
pub enum HeaderMatch {
    /// 精确相等
    Exact(String),
    /// 前缀匹配
    Prefix(String),
    /// 正则匹配(已预编译)
    Regex(RegexSpec),
}

impl HeaderMatch {
    /// 判断实际请求头值是否匹配本规则。
    pub fn matches(&self, actual: &str) -> bool {
        match self {
            HeaderMatch::Exact(v) => actual == v,
            HeaderMatch::Prefix(v) => actual.starts_with(v),
            HeaderMatch::Regex(re) => re.is_match(actual),
        }
    }
}

// ==========================================
// 3. 动态配置数据模型 (来自原 galax-config)
// ==========================================

/// 服务级配置模型。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// 负载均衡策略名称。
    #[serde(default = "default_lb_policy")]
    pub lb_policy: String,
    /// 协议类型 (http / h2 / websocket)，默认 http
    #[serde(default)]
    pub scheme: UpstreamProtocol,
    /// 是否启用 TLS 传输加密，默认 false
    #[serde(default)]
    pub tls: bool,
    /// 健康检查配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheckConfig>,
    /// 服务级超时与 TCP Keepalive 保活配置
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutConfig>,
}

fn default_lb_policy() -> String {
    "round_robin".to_string()
}

/// 健康检查配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthCheckConfig {
    /// 检查类型: "tcp" | "http" | "https"
    #[serde(rename = "type")]
    pub check_type: String,
    /// HTTP/HTTPS 检查的请求路径, 默认 "/health"
    #[serde(default = "default_hc_path")]
    pub path: String,
    /// 探测间隔(秒), 默认 10
    #[serde(default = "default_hc_interval")]
    pub interval_secs: u64,
    /// 单次探测超时(毫秒), 默认 2000
    #[serde(default = "default_hc_timeout_ms")]
    pub timeout_ms: u64,
    /// 从「不健康→健康」需要的连续成功次数, 默认 2
    #[serde(default = "default_hc_consecutive_success")]
    pub consecutive_success: usize,
    /// 从「健康→不健康」需要的连续失败次数, 默认 3
    #[serde(default = "default_hc_consecutive_failure")]
    pub consecutive_failure: usize,
    /// 是否对所有实例并发执行探测, 默认 false
    #[serde(default)]
    pub parallel: bool,
}

fn default_hc_path() -> String {
    "/health".to_string()
}
fn default_hc_interval() -> u64 {
    10
}
fn default_hc_timeout_ms() -> u64 {
    2000
}
fn default_hc_consecutive_success() -> usize {
    2
}
fn default_hc_consecutive_failure() -> usize {
    3
}

/// 动态证书配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CertificateConfig {
    /// 证书唯一标识
    pub id: String,
    /// 证书 PEM 文件路径或内容
    pub cert: String,
    /// 私钥 PEM 文件路径或内容
    pub key: String,
}

/// 动态域名配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DomainConfig {
    /// 域名，例如 "api.example.com" 或 "*.example.com"
    pub host: String,
    /// 绑定的证书唯一标识，为空表示不绑定证书（仅明文 HTTP）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate_id: Option<String>,
    /// 是否启用 HTTPS 及其重定向策略 (off / on / force)
    #[serde(default = "default_enable_https")]
    pub enable_https: String,
}

fn default_enable_https() -> String {
    "off".to_string()
}

/// 动态配置内容视图。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynamicConfig {
    /// 路由定义列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteDefinition>,
    /// 全局插件列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub global_plugins: Vec<PluginDefinition>,
    /// 服务级配置映射
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub services: BTreeMap<String, ServiceConfig>,
    /// 证书列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub certificates: Vec<CertificateConfig>,
    /// 域名列表
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<DomainConfig>,
}

// ==========================================
// 4. 实例信息定义 (来自原 galax-discovery)
// ==========================================

/// 服务实例信息定义。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceInstance {
    /// 实例唯一标识，用于多源去重
    pub instance_id: String,
    /// 所属微服务名称
    pub service_name: String,
    /// 物理 IP 地址
    pub ip: String,
    /// 物理端口
    pub port: u16,
    /// 标签列表，用于灰度路由等场景
    #[serde(default)]
    pub tags: Vec<String>,
    /// 权重，默认值为 100
    #[serde(default = "default_weight")]
    pub weight: u32,
    /// 实例当前的活跃连接数
    #[serde(skip, default = "default_active_conns")]
    pub active_conns: Arc<AtomicUsize>,
}

fn default_weight() -> u32 {
    100
}

fn default_active_conns() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(0))
}

impl PartialEq for ServiceInstance {
    fn eq(&self, other: &Self) -> bool {
        self.instance_id == other.instance_id
            && self.service_name == other.service_name
            && self.ip == other.ip
            && self.port == other.port
            && self.tags == other.tags
            && self.weight == other.weight
    }
}

impl Eq for ServiceInstance {}

// ==========================================
// 5. 动态配置源契约 (来自原 galax-config/source/mod.rs)
// ==========================================

/// 动态配置源抽象。
#[async_trait]
pub trait ConfigSource: Send + Sync {
    /// 拉取最新的完整动态配置内容。
    async fn load_config(&self) -> Result<DynamicConfig>;

    /// 启动后台变更监听,返回配置推送通道的接收端。
    async fn watch(&self) -> Result<watch::Receiver<DynamicConfig>>;

    /// 将更新后的完整动态配置持久化写回到配置源。
    async fn save_config(&self, _config: &DynamicConfig) -> Result<()> {
        bail!("当前配置源不支持写入操作")
    }
}
