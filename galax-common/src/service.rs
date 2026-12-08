use std::fmt::{Display, Formatter, Result as FmtResult};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::timeout::TimeoutConfig;
use crate::upstream::UpstreamProtocol;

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
}
