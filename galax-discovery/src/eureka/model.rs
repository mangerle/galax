use serde::{Deserialize, Deserializer};
use std::collections::HashMap;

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

pub(crate) fn deserialize_one_or_many_lenient<'de, D, T>(
    deserializer: D,
) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let opt = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(val) = opt else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let items: Vec<serde_json::Value> = match serde_json::from_value(val.clone()) {
        Ok(arr) => arr,
        Err(_) => vec![val.clone()],
    };
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_value::<T>(item).ok())
        .collect())
}

pub(crate) fn deserialize_u16_from_number_or_string<'de, D>(
    deserializer: D,
) -> Result<u16, D::Error>
where
    D: Deserializer<'de>,
{
    let val = serde_json::Value::deserialize(deserializer)?;
    match val {
        serde_json::Value::Number(n) => n
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| serde::de::Error::custom("无效的端口数字")),
        serde_json::Value::String(s) => s
            .parse::<u16>()
            .map_err(|_| serde::de::Error::custom("无效的端口字符串")),
        _ => Err(serde::de::Error::custom("端口类型必须为数字或字符串")),
    }
}

pub(crate) fn deserialize_lenient_metadata<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let map = HashMap::<String, serde_json::Value>::deserialize(deserializer)?;
    Ok(map
        .into_iter()
        .filter_map(|(k, v)| match v {
            serde_json::Value::String(s) => Some((k, s)),
            serde_json::Value::Number(n) => Some((k, n.to_string())),
            serde_json::Value::Bool(b) => Some((k, b.to_string())),
            _ => None,
        })
        .collect())
}

pub(crate) fn deserialize_lenient_enabled<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(val) = val else {
        return Ok(None);
    };
    match val {
        serde_json::Value::Bool(b) => Ok(Some(b)),
        serde_json::Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "true" => Ok(Some(true)),
            "false" => Ok(Some(false)),
            _ => Ok(Some(false)),
        },
        _ => Ok(Some(false)),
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

pub(crate) type FetchAppsResult =
    anyhow::Result<(Option<String>, HashMap<String, Vec<crate::ServiceInstance>>)>;

/// 实例内容指纹:instance_id/ip/port/weight + metadata 签名。
pub(crate) type InstanceFingerprint<'a> = (&'a str, &'a str, u16, u32, Vec<(&'a str, &'a str)>);

/// metadata 指纹签名
pub(crate) fn metadata_signature(m: &HashMap<String, String>) -> Vec<(&str, &str)> {
    let mut pairs: Vec<(&str, &str)> = m.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    pairs.sort_unstable();
    pairs
}
