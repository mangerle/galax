use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 服务实例信息定义。
#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// 物理端口
    pub port: u16,
    /// 元数据(KV),用于灰度路由等场景;灰度插件按指定 key 的 value 匹配请求头
    #[serde(default)]
    pub metadata: HashMap<String, String>,
    /// 权重，默认值为 100
    #[serde(default = "ServiceInstance::default_weight")]
    pub weight: u32,
    /// 实例当前的活跃连接数
    #[serde(skip, default = "ServiceInstance::default_active_conns")]
    pub active_conns: Arc<AtomicUsize>,
}

impl ServiceInstance {
    fn default_weight() -> u32 {
        100
    }
    fn default_active_conns() -> Arc<AtomicUsize> {
        Arc::new(AtomicUsize::new(0))
    }
}

// 手动实现 PartialEq:排除 active_conns(Arc<AtomicUsize> 运行时状态)。
// 实例判等只基于身份与配置字段;反序列化来的实例各自持有独立计数器,不应参与相等性比较。
impl PartialEq for ServiceInstance {
    fn eq(&self, other: &Self) -> bool {
        self.instance_id == other.instance_id
            && self.service_name == other.service_name
            && self.ip == other.ip
            && self.port == other.port
            && self.metadata == other.metadata
            && self.weight == other.weight
    }
}

impl Eq for ServiceInstance {}

/// 在途连接数 RAII 守卫：构造时原子递增 `instance.active_conns`，
/// 析构（`Drop`）时自动执行饱和递减，确保异常路径、panic 或重试切换时零泄漏。
pub struct InFlightGuard {
    instance: Arc<ServiceInstance>,
}

impl InFlightGuard {
    /// 创建守卫并递增实例的在途连接计数。
    pub fn acquire(instance: Arc<ServiceInstance>) -> Self {
        instance.active_conns.fetch_add(1, Ordering::Relaxed);
        Self { instance }
    }

    /// 获取关联实例的共享引用。
    pub fn instance(&self) -> &Arc<ServiceInstance> {
        &self.instance
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        crate::atomic_saturating_dec(&self.instance.active_conns, Ordering::Relaxed);
    }
}

/// 服务发现多源配置枚举。支持 Static 本地发现、Nacos 动态发现和 DNS 域名发现。
///
/// 此处的「服务发现」指从注册中心拉取「某个服务名下的物理实例列表」,
/// 与动态配置源(路由/插件/服务策略)是两回事,二者可独立配置、分别对接不同后端。
///
/// 每个源携带稳定 `id`,作为 ConfigStore CRUD 定位键与运行期增删子客户端的标识;
/// 配置未显式提供时为空串,由消费方(启动构建/数据面事件处理)兜底生成。
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum DiscoveryConfig {
    /// 静态服务实例发现
    Static {
        /// 源唯一标识,用于 ConfigStore CRUD 与运行期增删定位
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
        /// 源唯一标识,用于 ConfigStore CRUD 与运行期增删定位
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
        password: Option<String>,
    },
    /// DNS 域名服务发现:定期解析域名,将 A 记录 IP 作为服务实例。
    ///
    /// `service_name` 是路由 `lb://` 引用的服务名,`domain` 是 DNS 解析目标,二者解耦。
    /// 适用于后端无注册中心、仅通过 DNS 暴露多 IP 的场景(如云厂商负载均衡器域名)。
    Dns {
        /// 源唯一标识,用于 ConfigStore CRUD 与运行期增删定位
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
        /// IP 版本过滤:"ipv4" 仅保留 IPv4 地址,"ipv6" 仅保留 IPv6,"both" 全部保留。
        /// 默认 "ipv4":多数网关部署环境无 IPv6 公网连通性,保留 IPv6 会导致轮询到不可达实例。
        #[serde(default = "DiscoveryConfig::default_dns_ip_version")]
        ip_version: String,
    },
    /// Eureka 服务发现:定期从 Eureka Server 全量拉取服务列表与实例。
    Eureka {
        /// 源唯一标识,用于 ConfigStore CRUD 与运行期增删定位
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
        password: Option<String>,
    },
}

/// 手写 Debug:Nacos/Eureka 源的 `password` 输出 `******`,避免注册中心凭据进
/// 日志/错误上下文(最小披露原则,与 UserDefinition 一致)。`GatewayConfig` 与
/// `DynamicConfig` 的 derive(Debug) 经字段级委托自动继承此脱敏,无需各自手写。
impl Debug for DiscoveryConfig {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::Static {
                id,
                enabled,
                services,
            } => f
                .debug_struct("Static")
                .field("id", id)
                .field("enabled", enabled)
                .field("services", services)
                .finish(),
            Self::Nacos {
                id,
                enabled,
                server_addr,
                namespace,
                group,
                username,
                password: _,
            } => f
                .debug_struct("Nacos")
                .field("id", id)
                .field("enabled", enabled)
                .field("server_addr", server_addr)
                .field("namespace", namespace)
                .field("group", group)
                .field("username", username)
                .field("password", &"******")
                .finish(),
            Self::Dns {
                id,
                enabled,
                service_name,
                domain,
                port,
                resolve_interval_secs,
                ip_version,
            } => f
                .debug_struct("Dns")
                .field("id", id)
                .field("enabled", enabled)
                .field("service_name", service_name)
                .field("domain", domain)
                .field("port", port)
                .field("resolve_interval_secs", resolve_interval_secs)
                .field("ip_version", ip_version)
                .finish(),
            Self::Eureka {
                id,
                enabled,
                service_urls,
                refresh_interval_secs,
                username,
                password: _,
            } => f
                .debug_struct("Eureka")
                .field("id", id)
                .field("enabled", enabled)
                .field("service_urls", service_urls)
                .field("refresh_interval_secs", refresh_interval_secs)
                .field("username", username)
                .field("password", &"******")
                .finish(),
        }
    }
}

/// 控制台返回给前端的发现源敏感凭据脱敏哨兵字符串。
pub const SECRET_MASK: &str = "******";

impl DiscoveryConfig {
    /// 默认启用状态(true)
    fn default_enabled() -> bool {
        true
    }

    /// DNS 重新解析间隔默认值(秒)
    fn default_dns_resolve_interval() -> u64 {
        30
    }

    /// DNS IP 版本过滤默认值
    fn default_dns_ip_version() -> String {
        "ipv4".to_string()
    }

    /// Eureka 重新拉取与解析间隔默认值(秒)
    fn default_eureka_refresh_interval() -> u64 {
        5
    }

    /// 获取是否启用该服务发现源
    pub fn is_enabled(&self) -> bool {
        match self {
            DiscoveryConfig::Static { enabled, .. } => *enabled,
            DiscoveryConfig::Nacos { enabled, .. } => *enabled,
            DiscoveryConfig::Dns { enabled, .. } => *enabled,
            DiscoveryConfig::Eureka { enabled, .. } => *enabled,
        }
    }

    /// 设置是否启用该服务发现源
    pub fn set_enabled(&mut self, is_enabled: bool) {
        match self {
            DiscoveryConfig::Static { enabled, .. } => *enabled = is_enabled,
            DiscoveryConfig::Nacos { enabled, .. } => *enabled = is_enabled,
            DiscoveryConfig::Dns { enabled, .. } => *enabled = is_enabled,
            DiscoveryConfig::Eureka { enabled, .. } => *enabled = is_enabled,
        }
    }

    /// 返回源唯一标识(可能为空串,由消费方兜底)。
    pub fn id(&self) -> &str {
        match self {
            DiscoveryConfig::Static { id, .. } => id,
            DiscoveryConfig::Nacos { id, .. } => id,
            DiscoveryConfig::Dns { id, .. } => id,
            DiscoveryConfig::Eureka { id, .. } => id,
        }
    }

    /// 返回源类型名称("Static" / "Nacos" / "Dns" / "Eureka"),供控制台展示与日志。
    pub fn type_name(&self) -> &'static str {
        match self {
            DiscoveryConfig::Static { .. } => "Static",
            DiscoveryConfig::Nacos { .. } => "Nacos",
            DiscoveryConfig::Dns { .. } => "Dns",
            DiscoveryConfig::Eureka { .. } => "Eureka",
        }
    }

    /// 若 id 为空,按类型兜底生成(Static 用服务名、Nacos 用 server_addr、Dns 用 service_name、Eureka 用首个 service_url),
    /// 保证 ConfigStore 持久化与运行期增删可定位。生产环境建议显式提供 id。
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
                        inst.instance_id = format!("{}#{}#{}", inst.ip, inst.port, svc_name);
                    }
                }
            }
        }
    }

    /// 序列化为面向控制台/外部展示的 JSON，对所有含密码的发现源变体（Nacos / Eureka）
    /// 统一将非空 `password` 脱敏为 [`SECRET_MASK`]。
    ///
    /// 采用穷尽 `match` 而非按名称字符串判断，确保未来新增发现源类型时由编译器强制检查脱敏覆盖。
    pub fn to_redacted_json(&self) -> serde_json::Value {
        let mut cfg_json = serde_json::to_value(self).unwrap_or(serde_json::json!(null));
        let has_password = match self {
            DiscoveryConfig::Nacos { password, .. } | DiscoveryConfig::Eureka { password, .. } => {
                password.is_some()
            }
            DiscoveryConfig::Static { .. } | DiscoveryConfig::Dns { .. } => false,
        };
        if has_password && let Some(obj) = cfg_json.as_object_mut() {
            obj.insert("password".to_string(), serde_json::json!(SECRET_MASK));
        }
        cfg_json
    }

    /// 还原控制台更新请求中以 [`SECRET_MASK`] 哨兵占位提交的密码字段，保留 `original` 中的真实密码。
    ///
    /// 若新提交的密码为其他值（新明文密码或 `None`），则保持新值不变。
    pub fn restore_redacted_secrets(&mut self, original: &Self) {
        match (self, original) {
            (
                DiscoveryConfig::Nacos {
                    password: new_pw, ..
                },
                DiscoveryConfig::Nacos {
                    password: old_pw, ..
                },
            )
            | (
                DiscoveryConfig::Eureka {
                    password: new_pw, ..
                },
                DiscoveryConfig::Eureka {
                    password: old_pw, ..
                },
            ) => {
                if new_pw.as_deref() == Some(SECRET_MASK) {
                    *new_pw = old_pw.clone();
                }
            }
            (DiscoveryConfig::Static { .. }, _)
            | (DiscoveryConfig::Dns { .. }, _)
            | (DiscoveryConfig::Nacos { .. }, _)
            | (DiscoveryConfig::Eureka { .. }, _) => {}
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
            active_conns: Default::default(),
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
            ip_version: "ipv4".to_string(),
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
            ip_version: "ipv4".to_string(),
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
            ip_version: "ipv4".to_string(),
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

    #[test]
    fn discovery_redacts_and_restores_nacos_and_eureka_passwords() {
        let eureka = DiscoveryConfig::Eureka {
            id: "eu-1".to_string(),
            enabled: true,
            service_urls: vec!["http://127.0.0.1:8761/eureka".to_string()],
            refresh_interval_secs: 5,
            username: Some("admin".to_string()),
            password: Some("eureka-secret".to_string()),
        };
        let redacted = eureka.to_redacted_json();
        assert_eq!(redacted["password"], SECRET_MASK);

        // 提交哨兵应还原为原密码
        let mut updated_with_mask = DiscoveryConfig::Eureka {
            id: "eu-1".to_string(),
            enabled: true,
            service_urls: vec!["http://127.0.0.1:8761/eureka".to_string()],
            refresh_interval_secs: 10,
            username: Some("admin".to_string()),
            password: Some(SECRET_MASK.to_string()),
        };
        updated_with_mask.restore_redacted_secrets(&eureka);
        match &updated_with_mask {
            DiscoveryConfig::Eureka { password, .. } => {
                assert_eq!(password.as_deref(), Some("eureka-secret"));
            }
            _ => unreachable!(),
        }

        // 提交新明文密码应覆盖原密码
        let mut updated_with_new_pw = DiscoveryConfig::Nacos {
            id: "na-1".to_string(),
            enabled: true,
            server_addr: "http://127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            username: Some("nacos".to_string()),
            password: Some("new-secret".to_string()),
        };
        let orig_nacos = DiscoveryConfig::Nacos {
            id: "na-1".to_string(),
            enabled: true,
            server_addr: "http://127.0.0.1:8848".to_string(),
            namespace: None,
            group: None,
            username: Some("nacos".to_string()),
            password: Some("old-secret".to_string()),
        };
        assert_eq!(orig_nacos.to_redacted_json()["password"], SECRET_MASK);
        updated_with_new_pw.restore_redacted_secrets(&orig_nacos);
        match &updated_with_new_pw {
            DiscoveryConfig::Nacos { password, .. } => {
                assert_eq!(password.as_deref(), Some("new-secret"));
            }
            _ => unreachable!(),
        }
    }
}
