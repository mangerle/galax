use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use galax_router::{PluginDefinition, RouteDefinition};

/// 上游协议方案。用于服务级配置 [`ServiceConfig::scheme`],
/// 决定「服务发现衍生的兜底路由」到该服务后端时走 HTTP 还是 HTTPS。
///
/// **作用范围**:仅作用于 `merge_routes` 生成的动态兜底路由。
/// 显式路由的协议由路由 `uri` 的 scheme(`lb://` vs `lbs://`)决定,不受此字段影响。
///
/// **与下游 TLS 的区别**:本字段控制「上游加密」(网关→后端);
/// 下游 TLS 终止(客户端→网关)由静态配置 `tls` 段控制,二者相互独立。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    /// 明文 HTTP 上游(生成 `lb://` 兜底路由)
    #[default]
    Http,
    /// HTTPS 上游(生成 `lbs://` 兜底路由)
    Https,
}

/// 服务级配置模型。
///
/// 对应动态配置 YAML `services` 字段中以服务名为键的单个对象,
/// 键值即为该服务在服务发现中的注册名。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceConfig {
    /// 负载均衡策略名称。合法值(大小写不敏感)及别名:
    /// - `round_robin`
    /// - `random`
    /// - `weighted_round_robin`(别名 `wrr`)
    /// - `weighted_random`(别名 `wr`、`weight`)
    /// - `least_connections`(别名 `least_conn`、`lc`)
    /// - `p2c`(别名 `power_of_two_choices`)
    ///
    /// 未指定时回落到 `round_robin`。未知值**不会静默生效**:首笔请求懒加载时
    /// 会在日志中告警并回落到 `round_robin`,实现「拼错策略名也可见」。
    /// 合法值定义在 galax-lb 的 `LbPolicy::from_policy_name`,此处不重复枚举,
    /// 避免跨 crate 硬编码漂移。
    ///
    /// 变更后由 `LoadBalancerRegistry::apply_policies` 驱逐旧实例,实现即时生效。
    #[serde(default = "default_lb_policy")]
    pub lb_policy: String,

    /// 到该服务后端的协议方案,仅作用于动态兜底路由(`merge_routes` 生成)。
    /// 默认 [`Scheme::Http`](生成 `lb://`);配 [`Scheme::Https`] 时生成 `lbs://`,
    /// 使自动发现的服务也能走 HTTPS 上游。
    ///
    /// 变更随 `services` 段热更新,与 `lb_policy` 同路径生效。
    #[serde(default)]
    pub scheme: Scheme,

    /// 健康检查配置。为 `None` 表示该服务不启用健康检查, 所有实例默认可用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheckConfig>,
}

fn default_lb_policy() -> String {
    "round_robin".to_string()
}

/// 健康检查配置模型。对应动态配置 YAML `services.<name>.health_check` 字段。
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

/// 动态配置内容。
///
/// 聚合所有可热更新的资源,作为网关运行期动态配置的「一份完整视图」。
/// 一个 [`ConfigSource`](crate::ConfigSource) 实现每次变更都会推送一份新的
/// [`DynamicConfig`],由上层原子替换,从而保证任意瞬间网关看到的都是完整、
/// 内部一致的配置内容。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DynamicConfig {
    /// 路由定义列表,来源于动态配置 YAML 的 `routes` 字段
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteDefinition>,

    /// 全局插件列表,作用于所有路由;来源于 YAML 的 `global_plugins` 字段
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub global_plugins: Vec<PluginDefinition>,

    /// 服务级配置映射,键为服务名,来源于 YAML 的 `services` 字段
    /// (以服务名为键的对象)。
    ///
    /// 使用 `BTreeMap` 而非 `HashMap`:配置加载为一次性操作,无需 O(1) 查找,
    /// 而 `BTreeMap` 提供确定的键序,便于测试断言与未来可能的配置回写。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub services: BTreeMap<String, ServiceConfig>,

    /// 证书列表，来源于 YAML 的 `certificates` 字段
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub certificates: Vec<CertificateConfig>,

    /// 域名列表，来源于 YAML 的 `domains` 字段
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<DomainConfig>,
}

impl DynamicConfig {
    /// 从 YAML 字符串反序列化并做语义校验。
    ///
    /// 供各 [`ConfigSource`](crate::ConfigSource) 实现共用,保证初始加载与变更回调
    /// 两条路径的解析/校验完全一致,避免逻辑漂移。源特定的错误前缀由调用方
    /// 用 `with_context` 叠加(如「单文件 xxx 失败」「Nacos 配置失败」)。
    pub fn parse_yaml(content: &str) -> Result<Self> {
        let config: DynamicConfig =
            serde_yaml::from_str(content).context("解析动态配置内容失败")?;
        config.validate().context("动态配置语义校验失败")?;
        Ok(config)
    }

    /// 校验配置语义,在反序列化后调用,实现"启动即暴露问题"。
    ///
    /// 当前校验项:
    /// - 路由 id 非空且唯一;
    /// - 路由 uri 非空;
    /// - 证书 id 非空且唯一;
    /// - 证书的 cert/key 字段非空;
    /// - 域名 host 非空且唯一;
    /// - 域名关联的 certificate_id 必须真实存在于证书列表中。
    ///
    /// 注:`lb_policy` 的合法性校验由 galax-lb 侧负责(合法值是其领域知识),
    /// 此处不做,避免跨 crate 硬编码漂移。未知值会在懒加载时告警回落,
    /// 而非静默生效。
    pub fn validate(&self) -> Result<()> {
        let mut seen_routes = HashSet::with_capacity(self.routes.len());
        for r in &self.routes {
            if r.id.is_empty() {
                bail!("存在空路由 id,路由 id 必须非空");
            }
            if r.uri.is_empty() {
                bail!("路由 [{}] 的 uri 为空", r.id);
            }
            if !seen_routes.insert(&r.id) {
                bail!("路由 id 重复: {}", r.id);
            }
        }

        let mut seen_certs = HashSet::with_capacity(self.certificates.len());
        for c in &self.certificates {
            if c.id.is_empty() {
                bail!("证书 id 不能为空");
            }
            if c.cert.is_empty() {
                bail!("证书 [{}] 的 cert 路径不能为空", c.id);
            }
            if c.key.is_empty() {
                bail!("证书 [{}] 的 key 路径不能为空", c.id);
            }
            if !seen_certs.insert(&c.id) {
                bail!("证书 id 重复: {}", c.id);
            }
        }

        let mut seen_domains = HashSet::with_capacity(self.domains.len());
        for d in &self.domains {
            if d.host.is_empty() {
                bail!("域名 host 不能为空");
            }
            if d.enable_https != "off" && d.enable_https != "on" && d.enable_https != "force" {
                bail!(
                    "域名 [{}] 的 enable_https 值 [{}] 不合法，必须为 off、on 或 force 之一",
                    d.host,
                    d.enable_https
                );
            }
            if !seen_domains.insert(&d.host) {
                bail!("域名 host 重复: {}", d.host);
            }
            if let Some(cert_id) = &d.certificate_id {
                if !seen_certs.contains(cert_id) {
                    bail!("域名 [{}] 绑定的证书 id [{}] 不存在", d.host, cert_id);
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_accepts_valid_config() {
        let cfg = DynamicConfig {
            routes: vec![
                RouteDefinition::new("a", "lb://svc-a"),
                RouteDefinition::new("b", "http://x"),
            ],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![CertificateConfig {
                id: "c1".to_string(),
                cert: "cert-path".to_string(),
                key: "key-path".to_string(),
            }],
            domains: vec![DomainConfig {
                host: "api.example.com".to_string(),
                certificate_id: Some("c1".to_string()),
                enable_https: "on".to_string(),
            }],
        };
        assert!(cfg.validate().is_ok(), "合法配置应通过校验");
    }

    #[test]
    fn test_validate_rejects_duplicate_route_id() {
        let cfg = DynamicConfig {
            routes: vec![
                RouteDefinition::new("dup", "lb://a"),
                RouteDefinition::new("dup", "lb://b"),
            ],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![],
        };
        let err = cfg.validate().expect_err("重复 id 应校验失败");
        assert!(
            format!("{:?}", err).contains("重复"),
            "错误信息应提示重复,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_route_id() {
        let cfg = DynamicConfig {
            routes: vec![RouteDefinition::new("", "lb://a")],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![],
        };
        let err = cfg.validate().expect_err("空 id 应校验失败");
        assert!(
            format!("{:?}", err).contains("空路由 id"),
            "错误信息应提示空 id,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_empty_uri() {
        let cfg = DynamicConfig {
            routes: vec![RouteDefinition::new("ok-id", "")],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![],
        };
        let err = cfg.validate().expect_err("空 uri 应校验失败");
        assert!(
            format!("{:?}", err).contains("uri 为空"),
            "错误信息应提示空 uri,实际:{}",
            err
        );
    }

    #[test]
    fn test_validate_rejects_invalid_certificate_binding() {
        let cfg = DynamicConfig {
            routes: vec![],
            global_plugins: vec![],
            services: BTreeMap::new(),
            certificates: vec![],
            domains: vec![DomainConfig {
                host: "api.example.com".to_string(),
                certificate_id: Some("non-existent".to_string()),
                enable_https: "off".to_string(),
            }],
        };
        let err = cfg.validate().expect_err("不存在的证书绑定应失败");
        assert!(
            format!("{:?}", err).contains("不存在"),
            "错误信息应提示证书不存在,实际:{}",
            err
        );
    }
}
