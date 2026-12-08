use galax_common::{LbPolicy, TimeoutConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceConfigPayload {
    pub lb_policy: LbPolicy,
    pub protocol: Option<String>,
    pub tls: Option<bool>,
    pub health_check: Option<galax_config::dynamic::HealthCheckConfig>,
    pub timeout: Option<TimeoutConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfigPayload {
    pub enabled: bool,
    pub config_yaml: String,
    pub priority: Option<i32>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainPayload {
    pub name: String,
    pub protocol: String,
    pub cert_identifier: Option<String>,
    pub must_https: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CertificatePayload {
    pub name: String,
    pub cert: String,
    pub key: String,
}
