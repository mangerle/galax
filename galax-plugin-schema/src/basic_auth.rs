//! BasicAuth 插件配置类型、展示元数据与纯配置校验。

use std::str::FromStr;

use http::header::HeaderName;
use serde::Deserialize;

use crate::{PluginMeta, parse_plugin_config};

/// BasicAuth realm 默认值。
pub fn default_realm() -> String {
    "Galax Realm".to_string()
}

/// BasicAuth 账号条目配置。
#[derive(Deserialize, Clone, Debug)]
pub struct BasicAuthUser {
    pub username: String,
    pub password: String,
    pub client_id: Option<String>,
}

/// BasicAuth 插件配置。
#[derive(Deserialize, Debug)]
pub struct BasicAuthConfig {
    /// 允许的账号密码用户列表
    pub users: Vec<BasicAuthUser>,
    /// 鉴权失败时 `WWW-Authenticate` 头返回的 Realm 名称（默认 `"Galax Realm"`）
    #[serde(default = "default_realm")]
    pub realm: String,
    /// 验证通过后向下游注入用户名的 Header 键名（如 `"X-Consumer-Username"`，可选）
    #[serde(default)]
    pub inject_user_header: Option<String>,
    /// 验证通过后向下游注入 Client ID 的 Header 键名（如 `"X-Consumer-Id"`，可选）
    #[serde(default)]
    pub inject_client_header: Option<String>,
    /// 转发给上游前是否剥离 Authorization 请求头（默认 `true`）
    #[serde(default = "crate::default_true")]
    pub hide_credentials: bool,
}

/// 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "BasicAuth",
    title: "Basic Auth 账密鉴权 (BasicAuth)",
    description: "解析 HTTP 标准 Basic Base64 账密凭证，验证失败返回 401 提示框 Header，支持用户名注入与凭证自动剥离。",
    category: "auth",
};

/// 校验 BasicAuth 配置字段合法性（无副作用，供启动构建与控制台预检复用）。
///
/// # Errors
/// 用户列表为空、账号或密码为空、密码超过 55 字节、realm 含非法字符或注入 Header 名非法时返回中文错误。
pub fn validate_config_fields(config: &BasicAuthConfig) -> anyhow::Result<()> {
    if config.users.is_empty() {
        anyhow::bail!("BasicAuth 插件必须包含至少一个用户账号配置");
    }
    for user in &config.users {
        if user.username.trim().is_empty() {
            anyhow::bail!("BasicAuth 用户账号的 username 不能为空");
        }
        if user.password.is_empty() {
            anyhow::bail!(
                "BasicAuth 用户账号 [{}] 的 password 不能为空,空密码会让认证形同虚设",
                user.username
            );
        }
        if user.password.len() > 55 {
            anyhow::bail!(
                "BasicAuth 用户账号 [{}] 的 password 超过 55 字节上限(防时序侧信道)",
                user.username
            );
        }
    }
    if config.realm.contains('"') || config.realm.contains('\r') || config.realm.contains('\n') {
        anyhow::bail!("BasicAuth realm 不能包含双引号或 CR/LF 字符");
    }
    if let Some(ref h_name) = config.inject_user_header {
        HeaderName::from_str(h_name)
            .map_err(|e| anyhow::anyhow!("无效的注入 Header 名称 [{}]: {}", h_name, e))?;
    }
    if let Some(ref h_name) = config.inject_client_header {
        HeaderName::from_str(h_name)
            .map_err(|e| anyhow::anyhow!("无效的注入 Header 名称 [{}]: {}", h_name, e))?;
    }
    Ok(())
}

/// 从 JSON 参数反序列化并校验 BasicAuth 配置。
///
/// # Errors
/// 配置反序列化失败或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: BasicAuthConfig = parse_plugin_config::<BasicAuthConfig>(META.name, args)?;
    validate_config_fields(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
