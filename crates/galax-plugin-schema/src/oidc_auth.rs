//! OidcAuth（OIDC / OAuth2 授权码流）插件配置类型、展示元数据与纯配置校验。

use std::collections::BTreeMap;

use galax_model::SecretString;
use serde::{Deserialize, Serialize};

use crate::{PluginMeta, parse_header_name, parse_plugin_config};

/// OidcAuth 插件展示元数据（`category = "auth"` 自动受控制台最小权限 RBAC 保护）。
pub const META: PluginMeta = PluginMeta {
    name: "OidcAuth",
    title: "OIDC 单点登录 (OidcAuth)",
    description: "完整 OAuth2/OIDC 授权码流（PKCE + state + nonce）、JWKS 验签、AES-256-GCM 加密 Cookie 与可选 Redis 有状态会话。",
    category: "auth",
};

/// OIDC 会话存储后端。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OidcSessionStore {
    /// 无状态加密 Cookie 模式（默认，零外部依赖，多节点共享 `session_secret` 即可互通）。
    #[default]
    Cookie,
    /// 有状态 Redis 会话模式（Cookie 仅存不透明 `session_id`，完整 Token 托管于 Redis，支持服务端主动注销）。
    Redis {
        /// Redis 会话键命名空间（默认 `"default"`）。
        #[serde(default = "default_redis_namespace")]
        namespace: String,
        /// 单次 Redis 会话读写超时（毫秒，默认 `100`，范围 `10..=5000`）。
        #[serde(default = "default_redis_timeout_ms")]
        timeout_ms: u64,
    },
}

/// 未登录请求的处理策略。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OidcUnauthAction {
    /// 自动判定（默认）：`Accept` 含 `text/html` 的浏览器导航请求 302 跳转至 IdP，其余 API/XHR 返回 401。
    #[default]
    Auto,
    /// 始终 302 重定向至 IdP 登录页。
    Redirect,
    /// 始终返回 401 Unauthorized JSON。
    Deny,
}

/// Token 端点客户端认证方式。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OidcTokenAuthMethod {
    /// HTTP Basic（`Authorization: Basic base64(client_id:client_secret)`，RFC 6749 默认推荐）。
    #[default]
    ClientSecretBasic,
    /// 表单正文携带 `client_id` 与 `client_secret`。
    ClientSecretPost,
}

/// Cookie `SameSite` 属性。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OidcSameSite {
    #[default]
    Lax,
    Strict,
    None,
}

impl OidcSameSite {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lax => "Lax",
            Self::Strict => "Strict",
            Self::None => "None",
        }
    }
}

/// OidcAuth 插件配置结构体。
#[derive(Clone, Deserialize)]
pub struct OidcAuthConfig {
    /// OIDC Issuer 基地址（用于拉取 `/.well-known/openid-configuration` 并校验 `id_token.iss`）。
    pub issuer: String,
    /// OAuth2 客户端 ID。
    pub client_id: String,
    /// OAuth2 客户端密钥。
    pub client_secret: SecretString,
    /// 在 IdP 登记的回调完整 URL（如 `https://app.example.com/__galax/oidc/callback`）。
    pub redirect_uri: String,
    /// 网关拦截授权回调的本地路径（默认 `"/__galax/oidc/callback"`）。
    #[serde(default = "default_callback_path")]
    pub callback_path: String,
    /// 可选登出路径（默认 `Some("/__galax/oidc/logout")`）。
    #[serde(default = "default_logout_path")]
    pub logout_path: Option<String>,
    /// 登出后的跳转目标 URL（可选）。
    #[serde(default)]
    pub post_logout_redirect_uri: Option<String>,
    /// 申请的 OAuth2 Scopes（默认 `["openid", "profile", "email"]`）。
    #[serde(default = "default_scopes")]
    pub scopes: Vec<String>,
    /// 会话与事务 Cookie 的 AEAD 加密主密钥（至少 16 字节，建议 32 字节以上随机字符串）。
    pub session_secret: SecretString,
    /// 会话存储后端（默认无状态加密 Cookie）。
    #[serde(default)]
    pub session_store: OidcSessionStore,
    /// 会话 Cookie 名称（默认 `"galax_oidc_session"`）。
    #[serde(default = "default_cookie_name")]
    pub cookie_name: String,
    /// 是否为 Cookie 附加 `Secure` 属性（生产 HTTPS 必须保持 `true`）。
    #[serde(default = "crate::default_true")]
    pub cookie_secure: bool,
    /// Cookie `SameSite` 属性（默认 `Lax`）。
    #[serde(default)]
    pub cookie_same_site: OidcSameSite,
    /// 可选 Cookie `Domain` 属性。
    #[serde(default)]
    pub cookie_domain: Option<String>,
    /// 会话有效期（秒，默认 `3600`，范围 `60..=604800`）。
    #[serde(default = "default_session_ttl_secs")]
    pub session_ttl_secs: u64,
    /// 登录事务（`state`/`nonce`/`PKCE`）Cookie 有效期（秒，默认 `300`，范围 `30..=1800`）。
    #[serde(default = "default_transaction_ttl_secs")]
    pub transaction_ttl_secs: u64,
    /// 未登录请求策略（默认 `auto`）。
    #[serde(default)]
    pub unauth_action: OidcUnauthAction,
    /// Token 端点客户端认证方式（默认 `client_secret_basic`）。
    #[serde(default)]
    pub token_auth_method: OidcTokenAuthMethod,
    /// 是否启用 PKCE `S256`（默认 `true`）。
    #[serde(default = "crate::default_true")]
    pub pkce_enabled: bool,
    /// JWKS 公钥缓存 TTL（秒，默认 `3600`，范围 `60..=86400`）。
    #[serde(default = "default_jwks_cache_ttl_secs")]
    pub jwks_cache_ttl_secs: u64,
    /// Discovery / JWKS / Token 请求超时（毫秒，默认 `5000`，范围 `200..=30000`）。
    #[serde(default = "default_discovery_timeout_ms")]
    pub discovery_timeout_ms: u64,
    /// 是否允许向非回环地址发起明文 HTTP OIDC 请求（默认 `false`，仅内网/开发环境显式开启）。
    #[serde(default)]
    pub allow_plain_http: bool,
    /// 从 `id_token` claims 注入到上游请求头的映射表（`claim_name -> Header-Name`）。
    #[serde(default)]
    pub inject_claims: BTreeMap<String, String>,
    /// 可选：将 `access_token` 注入上游请求头名称（如 `"Authorization"` 或 `"X-Access-Token"`）。
    #[serde(default)]
    pub inject_access_token_header: Option<String>,
    /// 可选：将 `id_token` 注入上游请求头名称。
    #[serde(default)]
    pub inject_id_token_header: Option<String>,
    /// 免登录放行路径列表（支持精确路径或前缀通配如 `"/public/*"`）。
    #[serde(default)]
    pub exclude_paths: Vec<String>,
    /// 可选：显式覆盖授权端点 URL（跳过 Discovery 或用于离线环境）。
    #[serde(default)]
    pub authorization_endpoint: Option<String>,
    /// 可选：显式覆盖 Token 端点 URL。
    #[serde(default)]
    pub token_endpoint: Option<String>,
    /// 可选：显式覆盖 JWKS URI。
    #[serde(default)]
    pub jwks_uri: Option<String>,
    /// 可选：显式覆盖 IdP 登出端点 URL。
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
    /// 可选：国密 SM2 `id_token` 验签公钥 PEM（适配政企统一认证平台）。
    #[serde(default)]
    pub sm2_public_key: Option<String>,
}

fn default_redis_namespace() -> String {
    "default".to_string()
}

const fn default_redis_timeout_ms() -> u64 {
    100
}

fn default_callback_path() -> String {
    "/__galax/oidc/callback".to_string()
}

fn default_logout_path() -> Option<String> {
    Some("/__galax/oidc/logout".to_string())
}

fn default_scopes() -> Vec<String> {
    vec![
        "openid".to_string(),
        "profile".to_string(),
        "email".to_string(),
    ]
}

fn default_cookie_name() -> String {
    "galax_oidc_session".to_string()
}

const fn default_session_ttl_secs() -> u64 {
    3600
}

const fn default_transaction_ttl_secs() -> u64 {
    300
}

const fn default_jwks_cache_ttl_secs() -> u64 {
    3600
}

const fn default_discovery_timeout_ms() -> u64 {
    5000
}

fn validate_endpoint_url(raw: &str, label: &str, allow_plain_http: bool) -> anyhow::Result<()> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|err| anyhow::anyhow!("OidcAuth {label} URL 非法: {err}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        anyhow::bail!("OidcAuth {label} URL 禁止包含 userinfo 凭据");
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("OidcAuth {label} URL 缺少主机名"))?;
    let clean_host = host.trim_start_matches('[').trim_end_matches(']');
    let is_loopback = clean_host.eq_ignore_ascii_case("localhost")
        || clean_host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    match parsed.scheme() {
        "https" => Ok(()),
        "http" if allow_plain_http || is_loopback => Ok(()),
        other => {
            anyhow::bail!("OidcAuth {label} 不允许协议 {other}（仅允许 HTTPS 或本机回环 HTTP）")
        }
    }
}

/// 校验 OidcAuth 配置语义合法性。
///
/// # Errors
/// 必填字段缺失、URL 非法、密钥过短、TTL/超时越界、Cookie 名称或注入头名非法时返回中文错误。
pub fn validate_oidc_auth_config(config: &OidcAuthConfig) -> anyhow::Result<()> {
    if config.issuer.trim().is_empty() {
        anyhow::bail!("OidcAuth issuer 不能为空");
    }
    validate_endpoint_url(&config.issuer, "issuer", config.allow_plain_http)?;
    if config.client_id.trim().is_empty() {
        anyhow::bail!("OidcAuth client_id 不能为空");
    }
    if config.client_secret.expose_secret().trim().is_empty() {
        anyhow::bail!("OidcAuth client_secret 不能为空");
    }
    validate_endpoint_url(
        &config.redirect_uri,
        "redirect_uri",
        config.allow_plain_http,
    )?;
    if !config.callback_path.starts_with('/') {
        anyhow::bail!("OidcAuth callback_path 必须以 / 开头");
    }
    if let Some(ref logout_path) = config.logout_path
        && !logout_path.starts_with('/')
    {
        anyhow::bail!("OidcAuth logout_path 必须以 / 开头");
    }
    if config.session_secret.expose_secret().len() < 16 {
        anyhow::bail!("OidcAuth session_secret 长度至少为 16 字节（建议 32 字节以上随机字符串）");
    }
    if config.cookie_name.trim().is_empty()
        || !config
            .cookie_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        anyhow::bail!("OidcAuth cookie_name 仅允许字母、数字、下划线与连字符");
    }
    if config.cookie_same_site == OidcSameSite::None && !config.cookie_secure {
        anyhow::bail!("OidcAuth cookie_same_site=none 时必须启用 cookie_secure=true");
    }
    if !(60..=604_800).contains(&config.session_ttl_secs) {
        anyhow::bail!(
            "OidcAuth session_ttl_secs ({}) 必须在 60..=604800 范围内",
            config.session_ttl_secs
        );
    }
    if !(30..=1800).contains(&config.transaction_ttl_secs) {
        anyhow::bail!(
            "OidcAuth transaction_ttl_secs ({}) 必须在 30..=1800 范围内",
            config.transaction_ttl_secs
        );
    }
    if !(60..=86_400).contains(&config.jwks_cache_ttl_secs) {
        anyhow::bail!(
            "OidcAuth jwks_cache_ttl_secs ({}) 必须在 60..=86400 范围内",
            config.jwks_cache_ttl_secs
        );
    }
    if !(200..=30_000).contains(&config.discovery_timeout_ms) {
        anyhow::bail!(
            "OidcAuth discovery_timeout_ms ({}) 必须在 200..=30000 范围内",
            config.discovery_timeout_ms
        );
    }
    if let OidcSessionStore::Redis {
        namespace,
        timeout_ms,
    } = &config.session_store
    {
        if namespace.trim().is_empty() || namespace.len() > 64 {
            anyhow::bail!("OidcAuth session_store.namespace 长度必须在 1..=64 字节范围内");
        }
        if !(10..=5000).contains(timeout_ms) {
            anyhow::bail!(
                "OidcAuth session_store.timeout_ms ({timeout_ms}) 必须在 10..=5000 范围内"
            );
        }
    }
    if !config.scopes.iter().any(|s| s == "openid") {
        anyhow::bail!("OidcAuth scopes 必须包含 openid");
    }
    for header in config.inject_claims.values() {
        let _ = parse_header_name(header, "OidcAuth 注入 header 名")?;
    }
    if let Some(ref h) = config.inject_access_token_header {
        let _ = parse_header_name(h, "OidcAuth access_token 注入 header 名")?;
    }
    if let Some(ref h) = config.inject_id_token_header {
        let _ = parse_header_name(h, "OidcAuth id_token 注入 header 名")?;
    }
    for (label, opt_url) in [
        ("authorization_endpoint", &config.authorization_endpoint),
        ("token_endpoint", &config.token_endpoint),
        ("jwks_uri", &config.jwks_uri),
        ("end_session_endpoint", &config.end_session_endpoint),
        ("post_logout_redirect_uri", &config.post_logout_redirect_uri),
    ] {
        if let Some(u) = opt_url {
            validate_endpoint_url(u, label, config.allow_plain_http)?;
        }
    }
    Ok(())
}

/// 从 JSON 参数解析并校验 OidcAuth 插件配置。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: OidcAuthConfig = parse_plugin_config(args)?;
    validate_oidc_auth_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
