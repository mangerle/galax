use std::borrow::Borrow;
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::retry::RetryConfig;
use crate::timeout::TimeoutConfig;
use crate::upstream::UpstreamProtocol;

/// 服务名最大长度（字节）。
const MAX_SERVICE_NAME_LEN: usize = 128;

/// 服务名解析错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ServiceNameError {
    /// 服务名为空或仅包含空白。
    #[error("服务名不能为空")]
    Empty,
    /// 服务名超过长度上限。
    #[error("服务名长度 {actual} 超过上限 {max}")]
    TooLong { actual: usize, max: usize },
    /// 服务名包含非法字符。
    #[error("服务名 [{name}] 包含非法字符，仅支持字母、数字、下划线、中划线和点")]
    InvalidCharacter { name: String },
}

/// 已校验的服务名。
///
/// 服务发现结果来自外部注册中心，不能直接把原始字符串拼进路由路径或路由 ID。
/// 该类型把命名规则前移到数据边界，内部只流转已通过校验的服务名，避免特殊字符
/// 改变路径匹配语义或制造不可预测的指标标签。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ServiceName(String);

impl ServiceName {
    /// 校验并构造服务名。
    ///
    /// # Errors
    /// 当服务名为空、超过 128 字节或包含非法字符时返回 [`ServiceNameError`]。
    pub fn try_new(value: impl AsRef<str>) -> Result<Self, ServiceNameError> {
        let name = value.as_ref();
        if name.trim().is_empty() {
            return Err(ServiceNameError::Empty);
        }
        if name.len() > MAX_SERVICE_NAME_LEN {
            return Err(ServiceNameError::TooLong {
                actual: name.len(),
                max: MAX_SERVICE_NAME_LEN,
            });
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        {
            return Err(ServiceNameError::InvalidCharacter {
                name: name.to_string(),
            });
        }
        Ok(Self(name.to_string()))
    }

    /// 返回服务名原始字符串。
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 转换为拥有型字符串。
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl TryFrom<&str> for ServiceName {
    type Error = ServiceNameError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<String> for ServiceName {
    type Error = ServiceNameError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl Display for ServiceName {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ServiceName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for ServiceName {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// 负载均衡策略强类型枚举。
///
/// 在配置反序列化阶段即完成名称归一化与别名解析（Parse, Don't Validate），
/// 消除各层重复维护白名单数组及运行期字符串解析开销。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LbPolicy {
    /// 轮询（默认）
    #[default]
    RoundRobin,
    /// 随机
    Random,
    /// 平滑加权轮询（别名：`wrr`）
    WeightedRoundRobin,
    /// 加权随机（别名：`wr`、`weight`）
    WeightedRandom,
    /// 最少连接数（别名：`least_conn`、`lc`）
    LeastConnections,
    /// 二选一随机（别名：`power_of_two_choices`）
    PowerOfTwoChoices,
    /// 一致性哈希（别名：`ch`、`ketama`）
    ConsistentHash,
}

impl LbPolicy {
    /// 返回规范化后的 snake_case 策略名称。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RoundRobin => "round_robin",
            Self::Random => "random",
            Self::WeightedRoundRobin => "weighted_round_robin",
            Self::WeightedRandom => "weighted_random",
            Self::LeastConnections => "least_connections",
            Self::PowerOfTwoChoices => "p2c",
            Self::ConsistentHash => "consistent_hash",
        }
    }

    /// 大小写不敏感解析策略名称及兼容别名。
    ///
    /// 空字符串视为默认策略 [`LbPolicy::RoundRobin`]。
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "" | "round_robin" => Ok(Self::RoundRobin),
            "random" => Ok(Self::Random),
            "weighted_round_robin" | "wrr" => Ok(Self::WeightedRoundRobin),
            "weighted_random" | "wr" | "weight" => Ok(Self::WeightedRandom),
            "least_connections" | "least_conn" | "lc" => Ok(Self::LeastConnections),
            "p2c" | "power_of_two_choices" => Ok(Self::PowerOfTwoChoices),
            "consistent_hash" | "ch" | "ketama" => Ok(Self::ConsistentHash),
            _ => Err(format!(
                "未知的负载均衡策略 [{raw}]，可用策略: round_robin, random, \
                 weighted_round_robin(wrr), weighted_random(wr/weight), \
                 least_connections(least_conn/lc), p2c(power_of_two_choices), \
                 consistent_hash(ch/ketama)"
            )),
        }
    }
}

impl Display for LbPolicy {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(self.as_str())
    }
}

impl FromStr for LbPolicy {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_str(s)
    }
}

impl Serialize for LbPolicy {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LbPolicy {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_str(&s).map_err(serde::de::Error::custom)
    }
}

/// 主动健康检查协议类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HealthCheckType {
    /// TCP 端口连通性探测
    Tcp,
    /// 明文 HTTP 探测
    Http,
    /// HTTPS TLS 探测
    Https,
}

impl HealthCheckType {
    /// 返回规范化的小写类型标识。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Http => "http",
            Self::Https => "https",
        }
    }

    /// 大小写不敏感解析健康检查类型。
    pub fn parse_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tcp" => Ok(Self::Tcp),
            "http" => Ok(Self::Http),
            "https" => Ok(Self::Https),
            _ => Err(format!(
                "健康检查类型 [{raw}] 非法，仅支持 tcp / http / https"
            )),
        }
    }
}

impl Display for HealthCheckType {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(self.as_str())
    }
}

impl FromStr for HealthCheckType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_str(s)
    }
}

impl Serialize for HealthCheckType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for HealthCheckType {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse_str(&s).map_err(serde::de::Error::custom)
    }
}

/// 健康检查配置模型。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HealthCheckConfig {
    /// 检查类型: tcp | http | https
    #[serde(rename = "type")]
    pub check_type: HealthCheckType,
    /// HTTP/HTTPS 检查的请求路径, 默认 "/health"
    #[serde(default = "HealthCheckConfig::default_path")]
    pub path: String,
    /// 探测间隔(秒), 默认 10
    #[serde(default = "HealthCheckConfig::default_interval_secs")]
    pub interval_secs: u64,
    /// 单次探测超时(毫秒), 默认 2000
    #[serde(default = "HealthCheckConfig::default_timeout_ms")]
    pub timeout_ms: u64,
    /// 从「不健康→健康」需要的连续成功次数, 默认 2
    #[serde(default = "HealthCheckConfig::default_consecutive_success")]
    pub consecutive_success: usize,
    /// 从「健康→不健康」需要的连续失败次数, 默认 3
    #[serde(default = "HealthCheckConfig::default_consecutive_failure")]
    pub consecutive_failure: usize,
    /// 是否对所有实例并发执行探测, 默认 false
    #[serde(default)]
    pub parallel: bool,
}

impl HealthCheckConfig {
    fn default_path() -> String {
        "/health".to_string()
    }
    fn default_interval_secs() -> u64 {
        10
    }
    fn default_timeout_ms() -> u64 {
        2000
    }
    fn default_consecutive_success() -> usize {
        2
    }
    fn default_consecutive_failure() -> usize {
        3
    }
}

/// 服务级配置模型。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    /// 负载均衡策略。
    #[serde(default)]
    pub lb_policy: LbPolicy,
    /// 协议类型 (http / h2 / websocket)，默认 http
    #[serde(default)]
    pub protocol: UpstreamProtocol,
    /// 是否启用 TLS 传输加密，默认 false
    #[serde(default)]
    pub tls: bool,
    /// 健康检查配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheckConfig>,
    /// 服务级超时与 TCP Keepalive 保活配置
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<TimeoutConfig>,
    /// 服务级上游重试与弹性策略配置
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetryConfig>,
    /// 上游 TLS / mTLS 双向认证配置（Galax -> 上游服务端）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_tls: Option<UpstreamTlsConfig>,
}

/// 上游 TLS / mTLS 双向认证配置（Galax -> 上游服务）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamTlsConfig {
    /// 客户端证书 PEM 文件路径（与 `client_key` 成对配置以启用上游 mTLS）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,
    /// 客户端私钥 PEM 文件路径（与 `client_cert` 成对配置以启用上游 mTLS）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<String>,
    /// 校验上游服务端证书的自定义 CA 根证书 PEM 文件路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
    /// 是否校验上游服务端证书（默认 true）。
    #[serde(default = "UpstreamTlsConfig::default_true")]
    pub verify_cert: bool,
    /// 是否校验上游服务端证书主机名（默认 true）。
    #[serde(default = "UpstreamTlsConfig::default_true")]
    pub verify_hostname: bool,
}

impl Default for UpstreamTlsConfig {
    fn default() -> Self {
        Self {
            client_cert: None,
            client_key: None,
            ca_cert: None,
            verify_cert: true,
            verify_hostname: true,
        }
    }
}

impl UpstreamTlsConfig {
    fn default_true() -> bool {
        true
    }

    /// 校验上游 TLS / mTLS 配置的字段成对性与非空约束。
    ///
    /// # Errors
    /// 当 `client_cert` 与 `client_key` 未成对配置，或路径为空字符串时返回中文错误描述。
    pub fn validate(&self, owner: &str) -> Result<(), String> {
        match (&self.client_cert, &self.client_key) {
            (Some(cert), Some(key)) => {
                if cert.trim().is_empty() {
                    return Err(format!("{owner} 的 upstream_tls.client_cert 不能为空"));
                }
                if key.trim().is_empty() {
                    return Err(format!("{owner} 的 upstream_tls.client_key 不能为空"));
                }
            }
            (None, None) => {}
            _ => {
                return Err(format!(
                    "{owner} 的 upstream_tls.client_cert 与 client_key 必须成对配置"
                ));
            }
        }
        if let Some(ca) = &self.ca_cert
            && ca.trim().is_empty()
        {
            return Err(format!("{owner} 的 upstream_tls.ca_cert 不能为空"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_name_accepts_supported_characters() {
        let name = ServiceName::try_new("user-service.v2").expect("合法服务名");
        assert_eq!(name.as_str(), "user-service.v2");
    }

    #[test]
    fn upstream_tls_requires_paired_client_cert_and_key() {
        let valid = UpstreamTlsConfig {
            client_cert: Some("/etc/certs/client.crt".to_string()),
            client_key: Some("/etc/certs/client.key".to_string()),
            ca_cert: Some("/etc/certs/ca.crt".to_string()),
            verify_cert: true,
            verify_hostname: true,
        };
        assert!(valid.validate("服务 [s1]").is_ok());

        let unpaired = UpstreamTlsConfig {
            client_cert: Some("/etc/certs/client.crt".to_string()),
            client_key: None,
            ..Default::default()
        };
        assert!(unpaired.validate("服务 [s1]").is_err());

        let empty_ca = UpstreamTlsConfig {
            ca_cert: Some("   ".to_string()),
            ..Default::default()
        };
        assert!(empty_ca.validate("服务 [s1]").is_err());
    }

    #[test]
    fn service_name_rejects_path_metacharacters() {
        for invalid in ["user/service", "user*service", "{user}", " user "] {
            assert!(
                ServiceName::try_new(invalid).is_err(),
                "服务名 [{invalid}] 不应通过校验"
            );
        }
    }

    #[test]
    fn service_name_rejects_empty_and_oversized_values() {
        assert_eq!(ServiceName::try_new("   "), Err(ServiceNameError::Empty));
        let oversized = "a".repeat(MAX_SERVICE_NAME_LEN + 1);
        assert!(matches!(
            ServiceName::try_new(oversized),
            Err(ServiceNameError::TooLong { .. })
        ));
    }
}
