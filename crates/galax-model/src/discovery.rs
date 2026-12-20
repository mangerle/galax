use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::HashMap;
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::str::FromStr;

use crate::secret::SecretString;

/// DNS 服务发现的 IP 地址族过滤策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IpVersion {
    /// 仅保留 IPv4 地址（默认：多数网关环境无 IPv6 公网连通性）
    #[default]
    Ipv4,
    /// 仅保留 IPv6 地址
    Ipv6,
    /// 同时保留 IPv4 与 IPv6 地址
    Both,
}

impl IpVersion {
    /// 返回规范化字符串表示。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
            Self::Both => "both",
        }
    }

    /// 大小写不敏感解析 IP 版本过滤策略。
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ipv4" => Ok(Self::Ipv4),
            "ipv6" => Ok(Self::Ipv6),
            "both" => Ok(Self::Both),
            _ => Err(format!(
                "DNS ip_version [{raw}] 非法，须为 ipv4 / ipv6 / both"
            )),
        }
    }
}

impl Display for IpVersion {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(self.as_str())
    }
}

impl FromStr for IpVersion {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_str(s)
    }
}

impl Serialize for IpVersion {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for IpVersion {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_str(&s).map_err(serde::de::Error::custom)
    }
}

/// 服务实例信息定义（纯不可变值对象，不含 LB 运行时状态）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceInstance {
    /// 实例唯一标识，用于多源去重
    /// 运行期派生字段:配置层不参与序列化(Static 由 [`DiscoveryConfig::ensure_instances`] 按 `ip#port#service` 生成,
    /// Nacos 在实例映射时填充),确保多源同实例可去重
    #[serde(skip)]
    pub instance_id: String,
    /// 所属微服务名称
    /// 运行期派生字段:配置层不参与序列化(Static 由 [`DiscoveryConfig::ensure_instances`] 用所在服务名 HashMap key 填充,
    /// Nacos 在实例映射时填充)
    #[serde(skip)]
    pub service_name: String,
    /// 物理 IP 地址
    pub ip: String,
    /// 物理端口（`0` 表示由路由协议默认端口兜底，建议使用 [`Self::effective_port`] 获取有效端口）
    pub port: u16,
    /// 元数据(KV),用于灰度路由等场景;灰度插件按指定 key 的 value 匹配请求头
    #[serde(default)]
    pub metadata: HashMap<String, String>,
    /// 权重，默认值为 100
    #[serde(default = "ServiceInstance::default_weight")]
    pub weight: u32,
    /// 上游 TLS SNI 主机名（如 DNS 发现源解析前的原始域名），替代 metadata 中的 `_dns_domain` 魔法键
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sni_host: Option<String>,
}

impl ServiceInstance {
    fn default_weight() -> u32 {
        100
    }

    /// 生成多源去重使用的默认实例 ID：`ip#port#service_name`。
    ///
    /// 发现源未提供协议级实例 ID 时统一使用本格式，确保 Static、DNS、Eureka
    /// 等不同来源指向同一物理实例时能够被 Composite 正确去重。
    pub fn default_instance_id(ip: &str, port: u16, service_name: &str) -> String {
        format!("{ip}#{port}#{service_name}")
    }

    /// 返回实际连接端口：若配置端口为 `0`（如 DNS 未指定端口），则按是否 TLS 回落到 `443` / `80`。
    pub fn effective_port(&self, is_tls: bool) -> u16 {
        if self.port == 0 {
            if is_tls { 443 } else { 80 }
        } else {
            self.port
        }
    }
}

/// 服务发现多源配置枚举。支持 Static 本地发现、Nacos 动态发现和 DNS 域名发现。
///
/// 此处的「服务发现」指从注册中心拉取「某个服务名下的物理实例列表」,
/// 与动态配置源(路由/插件/服务策略)是两回事,二者可独立配置、分别对接不同后端。
///
/// 每个源携带稳定 `id`,作为动态配置仓库 CRUD 定位键与运行期增删子客户端的标识;
/// 配置未显式提供时为空串,由消费方(启动构建/数据面事件处理)兜底生成。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
pub enum DiscoveryConfig {
    /// 静态服务实例发现
    Static {
        /// 源唯一标识,用于动态配置仓库 CRUD 与运行期增删定位
        #[serde(default)]
        id: String,
        /// 是否启用该服务发现源(默认 true)
        #[serde(default = "DiscoveryConfig::default_enabled")]
        enabled: bool,
        /// 静态服务注册映射,键为服务名,值为该服务下的物理节点实例列表
        services: HashMap<String, Vec<ServiceInstance>>,
    },
    /// Nacos 服务发现
    Nacos {
        /// 源唯一标识,用于动态配置仓库 CRUD 与运行期增删定位
        #[serde(default)]
        id: String,
        /// 是否启用该服务发现源(默认 true)
        #[serde(default = "DiscoveryConfig::default_enabled")]
        enabled: bool,
        /// Nacos 服务器地址,例如 "http://127.0.0.1:8848"
        server_addr: String,
        /// 命名空间 ID,可选
        namespace: Option<String>,
        /// 监听组名称,可选,默认 DEFAULT_GROUP
        group: Option<String>,
        /// 认证用户名,可选
        username: Option<String>,
        /// 认证密码,可选
        password: Option<SecretString>,
    },
    /// DNS 域名服务发现:定期解析域名,将 A 记录 IP 作为服务实例。
    ///
    /// `service_name` 是路由 `lb://` 引用的服务名,`domain` 是 DNS 解析目标,二者解耦。
    /// 适用于后端无注册中心、仅通过 DNS 暴露多 IP 的场景(如云厂商负载均衡器域名)。
    Dns {
        /// 源唯一标识,用于动态配置仓库 CRUD 与运行期增删定位
        #[serde(default)]
        id: String,
        /// 是否启用该服务发现源(默认 true)
        #[serde(default = "DiscoveryConfig::default_enabled")]
        enabled: bool,
        /// 服务名,路由 uri 用 `lb://<service_name>` 引用此源。
        service_name: String,
        /// 待解析的域名,例如 "api.example.com"
        domain: String,
        /// 解析后的 IP 对应端口。省略时按路由 TLS 设置取默认值(80/443)。
        #[serde(default)]
        port: Option<u16>,
        /// DNS 重新解析间隔(秒),默认 30;设为 0 表示仅启动时解析一次,不周期轮询。
        #[serde(default = "DiscoveryConfig::default_dns_resolve_interval")]
        resolve_interval_secs: u64,
        /// IP 版本过滤:Ipv4 / Ipv6 / Both，默认 Ipv4。
        #[serde(default)]
        ip_version: IpVersion,
    },
    /// Eureka 服务发现:定期从 Eureka Server 全量拉取服务列表与实例。
    Eureka {
        /// 源唯一标识,用于动态配置仓库 CRUD 与运行期增删定位
        #[serde(default)]
        id: String,
        /// 是否启用该服务发现源(默认 true)
        #[serde(default = "DiscoveryConfig::default_enabled")]
        enabled: bool,
        /// Eureka 服务器地址列表(支持节点故障切换),例如 ["http://127.0.0.1:8761/eureka"]
        service_urls: Vec<String>,
        /// 重新拉取与解析间隔(秒),默认 5
        #[serde(default = "DiscoveryConfig::default_eureka_refresh_interval")]
        refresh_interval_secs: u64,
        /// 认证用户名,可选
        username: Option<String>,
        /// 认证密码,可选
        password: Option<SecretString>,
    },
    /// Kubernetes EndpointSlice 服务发现:直连 K8s API Server 拉取 `discovery.k8s.io/v1` EndpointSlice。
    ///
    /// 支持 In-Cluster 模式（自动读取 `KUBERNETES_SERVICE_HOST` 与 ServiceAccount Token/CA）
    /// 与显式集群外配置，无需独立 Controller 或 xDS 协议即可实现单二进制云原生接入。
    Kubernetes {
        /// 源唯一标识,用于动态配置仓库 CRUD 与运行期增删定位
        #[serde(default)]
        id: String,
        /// 是否启用该服务发现源(默认 true)
        #[serde(default = "DiscoveryConfig::default_enabled")]
        enabled: bool,
        /// 监听的命名空间；省略时监听全集群 EndpointSlice
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace: Option<String>,
        /// 可选标签选择器，例如 "app=order"
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label_selector: Option<String>,
        /// K8s API Server 地址（如 "https://10.96.0.1:443"）；省略时自动读取 In-Cluster 环境变量
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_server: Option<String>,
        /// Bearer Token；省略时自动读取 ServiceAccount Token 文件
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer_token: Option<SecretString>,
        /// 自定义 CA 根证书路径；省略时自动尝试读取 ServiceAccount CA 证书
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_cert_path: Option<String>,
        /// 是否跳过 TLS 证书校验（仅建议用于本地自签测试环境，默认 false）
        #[serde(default)]
        insecure_skip_tls_verify: bool,
        /// EndpointSlice 周期刷新间隔（秒），默认 5
        #[serde(default = "DiscoveryConfig::default_k8s_refresh_interval")]
        refresh_interval_secs: u64,
    },
}

impl DiscoveryConfig {
    /// 默认启用状态(true)
    fn default_enabled() -> bool {
        true
    }

    /// DNS 重新解析间隔默认值(秒)
    fn default_dns_resolve_interval() -> u64 {
        30
    }

    /// Eureka 重新拉取与解析间隔默认值(秒)
    fn default_eureka_refresh_interval() -> u64 {
        5
    }

    /// Kubernetes EndpointSlice 刷新间隔默认值(秒)
    fn default_k8s_refresh_interval() -> u64 {
        5
    }

    /// 获取是否启用该服务发现源
    pub fn is_enabled(&self) -> bool {
        match self {
            DiscoveryConfig::Static { enabled, .. } => *enabled,
            DiscoveryConfig::Nacos { enabled, .. } => *enabled,
            DiscoveryConfig::Dns { enabled, .. } => *enabled,
            DiscoveryConfig::Eureka { enabled, .. } => *enabled,
            DiscoveryConfig::Kubernetes { enabled, .. } => *enabled,
        }
    }

    /// 设置是否启用该服务发现源
    pub fn set_enabled(&mut self, is_enabled: bool) {
        match self {
            DiscoveryConfig::Static { enabled, .. } => *enabled = is_enabled,
            DiscoveryConfig::Nacos { enabled, .. } => *enabled = is_enabled,
            DiscoveryConfig::Dns { enabled, .. } => *enabled = is_enabled,
            DiscoveryConfig::Eureka { enabled, .. } => *enabled = is_enabled,
            DiscoveryConfig::Kubernetes { enabled, .. } => *enabled = is_enabled,
        }
    }

    /// 返回源唯一标识(可能为空串,由消费方兜底)。
    pub fn id(&self) -> &str {
        match self {
            DiscoveryConfig::Static { id, .. } => id,
            DiscoveryConfig::Nacos { id, .. } => id,
            DiscoveryConfig::Dns { id, .. } => id,
            DiscoveryConfig::Eureka { id, .. } => id,
            DiscoveryConfig::Kubernetes { id, .. } => id,
        }
    }

    /// 返回源类型名称("Static" / "Nacos" / "Dns" / "Eureka" / "Kubernetes"),供控制台展示与日志。
    pub fn type_name(&self) -> &'static str {
        match self {
            DiscoveryConfig::Static { .. } => "Static",
            DiscoveryConfig::Nacos { .. } => "Nacos",
            DiscoveryConfig::Dns { .. } => "Dns",
            DiscoveryConfig::Eureka { .. } => "Eureka",
            DiscoveryConfig::Kubernetes { .. } => "Kubernetes",
        }
    }

    /// 若 id 为空,按类型兜底生成(Static 用服务名、Nacos 用 server_addr、Dns 用 service_name、Eureka 用首个 service_url、Kubernetes 用 namespace),
    /// 保证动态配置仓库持久化与运行期增删可定位。生产环境建议显式提供 id。
    pub fn ensure_id(&mut self) {
        match self {
            DiscoveryConfig::Static { id, services, .. } => {
                if id.is_empty() {
                    let mut names: Vec<&str> = services.keys().map(|s| s.as_str()).collect();
                    names.sort();
                    *id = format!("static-{}", names.join(","));
                }
            }
            DiscoveryConfig::Nacos {
                id, server_addr, ..
            } => {
                if id.is_empty() {
                    *id = format!("nacos-{}", server_addr);
                }
            }
            DiscoveryConfig::Dns {
                id, service_name, ..
            } => {
                if id.is_empty() {
                    *id = format!("dns-{}", service_name);
                }
            }
            DiscoveryConfig::Eureka {
                id, service_urls, ..
            } => {
                if id.is_empty() {
                    let first = service_urls
                        .first()
                        .map(|s| s.as_str())
                        .unwrap_or("localhost");
                    *id = format!("eureka-{}", first);
                }
            }
            DiscoveryConfig::Kubernetes { id, namespace, .. } => {
                if id.is_empty() {
                    let ns = namespace.as_deref().unwrap_or("all");
                    *id = format!("k8s-{ns}");
                }
            }
        }
    }

    /// 补全 Static 源实例的缺省字段:
    /// - `service_name` 为空时用所在服务名(HashMap key)填充
    /// - `instance_id` 为空时按 `ip#port#service` 兜底,规则与 Nacos 客户端构建对齐,确保多源同实例可去重
    ///
    /// 仅 Static 源需要处理(Nacos 在实例映射时已填充,Dns 在解析时由客户端构造)。
    pub fn ensure_instances(&mut self) {
        if let DiscoveryConfig::Static { services, .. } = self {
            for (svc_name, list) in services.iter_mut() {
                for inst in list.iter_mut() {
                    if inst.service_name.is_empty() {
                        inst.service_name = svc_name.clone();
                    }
                    if inst.instance_id.is_empty() {
                        inst.instance_id =
                            ServiceInstance::default_instance_id(&inst.ip, inst.port, svc_name);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn make_instance(id: &str, svc: &str, ip: &str, port: u16) -> ServiceInstance {
        ServiceInstance {
            instance_id: id.to_string(),
            service_name: svc.to_string(),
            ip: ip.to_string(),
            port,
            metadata: HashMap::new(),
            weight: 100,
            sni_host: None,
        }
    }

    fn static_with(id: &str, svc: &str, insts: Vec<ServiceInstance>) -> DiscoveryConfig {
        let mut services = HashMap::new();
        services.insert(svc.to_string(), insts);
        DiscoveryConfig::Static {
            id: id.to_string(),
            enabled: true,
            services,
        }
    }

    #[test]
    fn ensure_instances_fills_empty_and_keeps_existing() {
        let mut src = static_with(
            "s1",
            "user-service",
            vec![
                make_instance("", "", "10.0.0.1", 8080),
                make_instance("custom-id", "kept-svc", "10.0.0.2", 8081),
            ],
        );
        src.ensure_instances();
        match src {
            DiscoveryConfig::Static { services, .. } => {
                let list = services.get("user-service").unwrap();
                // service_name 为空时用 HashMap key 填充
                assert_eq!(list[0].service_name, "user-service");
                // instance_id 为空时按 ip#port#service 兜底,规则与 nacos_impl.rs 对齐
                assert_eq!(list[0].instance_id, "10.0.0.1#8080#user-service");
                // 非空字段保留原值
                assert_eq!(list[1].service_name, "kept-svc");
                assert_eq!(list[1].instance_id, "custom-id");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn ensure_instances_noop_for_nacos() {
        let mut src = DiscoveryConfig::Nacos {
            id: "n1".to_string(),
            enabled: true,
            server_addr: "http://127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            username: None,
            password: None,
        };
        // Nacos 源不处理实例,不应 panic
        src.ensure_instances();
    }

    #[test]
    fn ensure_instances_noop_for_dns() {
        let mut src = DiscoveryConfig::Dns {
            id: "d1".to_string(),
            enabled: true,
            service_name: "my-api".to_string(),
            domain: "api.example.com".to_string(),
            port: Some(8080),
            resolve_interval_secs: 30,
            ip_version: IpVersion::Ipv4,
        };
        // Dns 源不处理实例(实例由客户端运行期 DNS 解析生成),不应 panic
        src.ensure_instances();
    }

    #[test]
    fn ensure_id_for_dns_uses_service_name() {
        let mut src = DiscoveryConfig::Dns {
            id: String::new(),
            enabled: true,
            service_name: "my-api".to_string(),
            domain: "api.example.com".to_string(),
            port: Some(8080),
            resolve_interval_secs: 30,
            ip_version: IpVersion::Ipv4,
        };
        src.ensure_id();
        assert_eq!(src.id(), "dns-my-api");
    }

    #[test]
    fn dns_type_name() {
        let src = DiscoveryConfig::Dns {
            id: "d1".to_string(),
            enabled: true,
            service_name: "my-api".to_string(),
            domain: "api.example.com".to_string(),
            port: Some(8080),
            resolve_interval_secs: 30,
            ip_version: IpVersion::Ipv4,
        };
        assert_eq!(src.type_name(), "Dns");
    }

    #[test]
    fn dns_default_resolve_interval() {
        // 反序列化时 resolve_interval_secs 缺省应取默认值 30
        let json = r#"{"type":"Dns","id":"d1","service_name":"my-api","domain":"api.example.com","port":8080}"#;
        let src: DiscoveryConfig = serde_json::from_str(json).unwrap();
        match src {
            DiscoveryConfig::Dns {
                resolve_interval_secs,
                ..
            } => {
                assert_eq!(resolve_interval_secs, 30);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn dns_port_defaults_to_none() {
        // port 省略时应反序列化为 None
        let json = r#"{"type":"Dns","id":"d1","service_name":"my-api","domain":"api.example.com"}"#;
        let src: DiscoveryConfig = serde_json::from_str(json).unwrap();
        match src {
            DiscoveryConfig::Dns { port, .. } => {
                assert_eq!(port, None);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn discovery_config_rejects_unknown_variant_field() {
        let json = r#"{"type":"Dns","id":"d1","service_name":"my-api","domain":"api.example.com","resolve_intervall_secs":5}"#;
        let err = serde_json::from_str::<DiscoveryConfig>(json)
            .expect_err("发现源字段拼写错误必须显式失败");
        assert!(
            err.to_string().contains("unknown field"),
            "错误信息应指出未知字段，实际: {err}"
        );
    }

    #[test]
    fn static_instance_skips_derived_fields_in_json() {
        // instance_id / service_name 为运行期派生字段,配置层序列化不应输出
        let src = static_with(
            "s1",
            "user-service",
            vec![make_instance("ignored-id", "ignored-svc", "10.0.0.1", 8080)],
        );
        let json = serde_json::to_string(&src).unwrap();
        assert!(
            !json.contains("instance_id"),
            "序列化不应包含 instance_id: {}",
            json
        );
        assert!(
            !json.contains("service_name"),
            "序列化不应包含 service_name: {}",
            json
        );
        // 配置字段仍正常输出
        assert!(json.contains("\"ip\":\"10.0.0.1\""));
    }
}
