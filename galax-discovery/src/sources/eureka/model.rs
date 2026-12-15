use std::collections::HashMap;
use std::fmt;

use serde::de::{IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use thiserror::Error;

use crate::DiscoveryErrorKind;

#[derive(Debug, Deserialize)]
pub(crate) struct EurekaResponseRoot {
    pub(crate) applications: EurekaApplicationsWrapper,
}

#[derive(Debug, Deserialize)]
pub(crate) struct EurekaApplicationsWrapper {
    #[serde(rename = "apps_hashcode", default)]
    pub(crate) apps_hashcode: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_one_or_many_lenient",
        rename = "application"
    )]
    pub(crate) application: Vec<EurekaApplication>,
}

/// Eureka XML→JSON 兼容的单对象/数组容器。
///
/// 直接使用 serde untagged 枚举完成分支判断，避免先转 `Value` 再克隆再二次反序列化；
/// 元素反序列化错误会正常上抛，不再静默丢弃单个实例或应用。
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

pub(crate) fn deserialize_one_or_many_lenient<'de, D, T>(
    deserializer: D,
) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    match Option::<OneOrMany<T>>::deserialize(deserializer)? {
        None => Ok(Vec::new()),
        Some(OneOrMany::One(item)) => Ok(vec![item]),
        Some(OneOrMany::Many(items)) => Ok(items),
    }
}

struct PortVisitor;

impl<'de> Visitor<'de> for PortVisitor {
    type Value = u16;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("端口数字或字符串")
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        u16::try_from(value).map_err(|_| E::custom("无效的端口数字"))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        u16::try_from(value).map_err(|_| E::custom("无效的端口数字"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        value
            .parse::<u16>()
            .map_err(|_| E::custom("无效的端口字符串"))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        self.visit_str(&value)
    }
}

pub(crate) fn deserialize_u16_from_number_or_string<'de, D>(
    deserializer: D,
) -> Result<u16, D::Error>
where
    D: Deserializer<'de>,
{
    deserializer.deserialize_any(PortVisitor)
}

enum LenientMetadataValue {
    String(String),
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Ignored,
}

impl LenientMetadataValue {
    fn into_string(self) -> Option<String> {
        match self {
            Self::String(value) => Some(value),
            Self::Bool(value) => Some(value.to_string()),
            Self::I64(value) => Some(value.to_string()),
            Self::U64(value) => Some(value.to_string()),
            Self::F64(value) => Some(value.to_string()),
            Self::Ignored => None,
        }
    }
}

struct MetadataValueVisitor;

impl<'de> Visitor<'de> for MetadataValueVisitor {
    type Value = LenientMetadataValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("任意可转换为字符串的标量或可忽略的复合值")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(LenientMetadataValue::String(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(LenientMetadataValue::String(value))
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(LenientMetadataValue::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(LenientMetadataValue::I64(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(LenientMetadataValue::U64(value))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E> {
        Ok(LenientMetadataValue::F64(value))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(LenientMetadataValue::Ignored)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(LenientMetadataValue::Ignored)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while sequence.next_element::<IgnoredAny>()?.is_some() {}
        Ok(LenientMetadataValue::Ignored)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(LenientMetadataValue::Ignored)
    }
}

impl<'de> Deserialize<'de> for LenientMetadataValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(MetadataValueVisitor)
    }
}

pub(crate) fn deserialize_lenient_metadata<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let map = HashMap::<String, LenientMetadataValue>::deserialize(deserializer)?;
    Ok(map
        .into_iter()
        .filter_map(|(key, value)| value.into_string().map(|value| (key, value)))
        .collect())
}

struct EnabledVisitor;

impl<'de> Visitor<'de> for EnabledVisitor {
    type Value = bool;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("布尔值或 true/false 字符串")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(value)
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(value.eq_ignore_ascii_case("true"))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(value.eq_ignore_ascii_case("true"))
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(false)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while sequence.next_element::<IgnoredAny>()?.is_some() {}
        Ok(false)
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(false)
    }
}

impl<'de> Deserialize<'de> for LenientEnabledValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(EnabledVisitor).map(Self)
    }
}

struct LenientEnabledValue(bool);

pub(crate) fn deserialize_lenient_enabled<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<LenientEnabledValue>::deserialize(deserializer)? {
        Some(value) => Ok(Some(value.0)),
        None => Ok(None),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct EurekaApplication {
    pub(crate) name: String,
    #[serde(
        default,
        deserialize_with = "deserialize_one_or_many_lenient",
        rename = "instance"
    )]
    pub(crate) instance: Vec<EurekaInstance>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct EurekaInstance {
    #[serde(rename = "instanceId")]
    pub(crate) instance_id: Option<String>,
    #[serde(rename = "ipAddr")]
    pub(crate) ip_addr: Option<String>,
    #[serde(rename = "hostName")]
    pub(crate) host_name: Option<String>,
    pub(crate) port: Option<EurekaPort>,
    #[serde(rename = "securePort")]
    pub(crate) secure_port: Option<EurekaPort>,
    pub(crate) status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lenient_metadata")]
    pub(crate) metadata: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct EurekaPort {
    #[serde(
        rename = "$",
        default,
        deserialize_with = "deserialize_u16_from_number_or_string"
    )]
    pub(crate) value: u16,
    #[serde(
        rename = "@enabled",
        default,
        deserialize_with = "deserialize_lenient_enabled"
    )]
    pub(crate) enabled: Option<bool>,
}

/// Eureka 拉取与解析领域错误。
#[derive(Debug, Error)]
pub(crate) enum EurekaFetchError {
    /// 未配置任何可请求的 Eureka 地址。
    #[error("未配置任何 Eureka URL")]
    NoUrls,
    /// 单个 URL 的 HTTP 请求或响应读取失败。
    #[error("请求 Eureka URL [{url}] 失败: {details}")]
    Request { url: String, details: String },
    /// Eureka 返回非成功状态码。
    #[error("Eureka URL [{url}] 返回错误状态码: {status}")]
    Status { url: String, status: u16 },
    /// 响应体超过安全上限。
    #[error("Eureka 响应体超过 {limit} 字节上限，已拒绝解析")]
    BodyTooLarge { limit: usize },
    /// 响应体不是合法 UTF-8。
    #[error("Eureka 响应体不是合法 UTF-8: {details}")]
    InvalidUtf8 { details: String },
    /// JSON 反序列化失败。
    #[error("解码 Eureka JSON 响应失败: {details}")]
    Decode { details: String },
    /// 所有配置 URL 均不可用。
    #[error("所有 Eureka URL 均不可达: {details}")]
    AllUnavailable { details: String },
}

impl EurekaFetchError {
    /// 映射为统一发现错误类别，供调用方按可恢复性决策。
    pub(crate) fn kind(&self) -> DiscoveryErrorKind {
        match self {
            Self::NoUrls
            | Self::Request { .. }
            | Self::Status { .. }
            | Self::AllUnavailable { .. } => DiscoveryErrorKind::Unavailable,
            Self::BodyTooLarge { .. } | Self::InvalidUtf8 { .. } | Self::Decode { .. } => {
                DiscoveryErrorKind::Protocol
            }
        }
    }
}

pub(crate) type FetchAppsResult =
    Result<(Option<String>, HashMap<String, Vec<crate::ServiceInstance>>), EurekaFetchError>;
