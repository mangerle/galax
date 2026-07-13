use crate::plugin::PluginDefinition;
use crate::route::RouteDefinition;
use crate::service::ServiceConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// HTTPS 模式枚举，控制域名的 HTTP/HTTPS 策略。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HttpsMode {
    /// 仅 HTTP，不启用 HTTPS（默认）
    #[default]
    Off,
    /// 同时支持 HTTP 和 HTTPS
    On,
    /// 强制将 HTTP 请求重定向至 HTTPS
    Force,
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
    /// HTTPS 模式：关闭 / 开启 / 强制重定向
    #[serde(default)]
    pub https_mode: HttpsMode,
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
