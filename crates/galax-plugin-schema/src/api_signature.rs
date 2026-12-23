//! API 签名校验插件配置类型、展示元数据与纯配置校验。

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

/// 声明 `X-Body-Sha256` 时请求体的默认缓冲上限（10MiB）：摘要校验通过前不转发任何块,
/// 请求体需整体驻留内存,必须设上限防高并发 OOM(超限直接 413 拒绝;路由侧
/// BodySizeLimit 插件可在本插件之前按需限制更小的总大小,或通过 `max_body_buffer_bytes` 调整)。
pub const BODY_BUFFER_LIMIT: usize = 10 * 1024 * 1024;

/// API 签名算法枚举。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiSignatureAlgorithm {
    /// HMAC-SHA256 对称签名。
    HmacSha256,
    /// 默认国密 HMAC-SM3 对称签名。
    #[default]
    HmacSm3,
    /// 国密 SM2 非对称签名（使用 `public_keys`）。
    Sm2,
}

/// API 签名校验插件配置。
#[derive(Deserialize)]
pub struct ApiSignatureConfig {
    pub clock_skew_seconds: Option<u64>,
    /// 签名算法，默认 `hmac_sm3`（可选 `hmac_sha256` / `sm2`）。
    #[serde(default)]
    pub algorithm: ApiSignatureAlgorithm,
    /// 对称算法（`hmac_sha256` / `hmac_sm3`）的 AppKey -> AppSecret 映射表。
    #[serde(default)]
    pub app_secrets: HashMap<String, String>,
    /// 非对称算法（`sm2`）的 AppKey -> 公钥 PEM 映射表。
    #[serde(default)]
    pub public_keys: HashMap<String, String>,
    /// 是否强制携带请求体的请求声明并校验 `X-Body-Sha256`（或 `X-Body-Sm3`），默认 `true`。
    /// 默认开启使请求体纳入签名完整性保护；仅对明确无请求体或无法改造客户端的
    /// 存量接入方可显式配置 `false` 退出（退出后请求体可被篡改而不影响验签）。
    pub require_body_sha256: Option<bool>,
    /// 声明请求体摘要时请求体的缓冲上限(字节),默认 10MiB。摘要校验
    /// 通过前请求体需整体驻留内存,按部署内存预算调小可收紧该占用面。
    pub max_body_buffer_bytes: Option<u64>,
}

/// 返回是否强制校验请求体摘要，未显式配置时默认开启（Fail-Secure）。
pub fn require_body_sha256(config: &ApiSignatureConfig) -> bool {
    config.require_body_sha256.unwrap_or(true)
}

/// 插件展示元数据。
pub const META: crate::PluginMeta = crate::PluginMeta {
    name: "ApiSignature",
    title: "API 签名校验 (ApiSignature)",
    description: "针对客户端请求携带的签名及时间戳进行完整性与合法性校验。",
    category: "auth",
};

/// 校验 API 签名插件配置的语义合法性。
///
/// # Errors
/// `app_secrets` 为空、AppKey/AppSecret 为空白、`clock_skew_seconds` 或
/// `max_body_buffer_bytes` 为 0 时返回中文错误。
pub fn validate_config(config: &ApiSignatureConfig) -> anyhow::Result<()> {
    if config.algorithm == ApiSignatureAlgorithm::Sm2 {
        if config.public_keys.is_empty() {
            anyhow::bail!("ApiSignature 使用 sm2 算法时必须包含至少一条 public_keys 配置");
        }
        for (app_key, pem) in &config.public_keys {
            if app_key.trim().is_empty() {
                anyhow::bail!("ApiSignature 配置中的 AppKey 不能为空白");
            }
            if !pem.contains("BEGIN PUBLIC KEY") || !pem.contains("END PUBLIC KEY") {
                anyhow::bail!(
                    "ApiSignature 配置中 AppKey [{}] 的 SM2 公钥必须为完整的 PEM 文本",
                    app_key
                );
            }
        }
    } else {
        if config.app_secrets.is_empty() {
            anyhow::bail!("ApiSignature 插件必须包含至少一条 app_secrets 配置");
        }
        for (app_key, app_secret) in &config.app_secrets {
            if app_key.trim().is_empty() {
                anyhow::bail!("ApiSignature 配置中的 AppKey 不能为空白");
            }
            if app_secret.trim().is_empty() {
                anyhow::bail!(
                    "ApiSignature 配置中 AppKey [{}] 的 AppSecret 不能为空",
                    app_key
                );
            }
        }
    }
    if config.clock_skew_seconds == Some(0) {
        anyhow::bail!("ApiSignature clock_skew_seconds 必须大于 0");
    }
    if config.max_body_buffer_bytes == Some(0) {
        anyhow::bail!("ApiSignature max_body_buffer_bytes 必须大于 0");
    }
    Ok(())
}

/// 从 JSON 参数反序列化并校验 ApiSignature 配置。
///
/// # Errors
/// JSON 结构不合法时返回中文解析错误。
pub fn validate_config_args(args: Option<&Value>) -> anyhow::Result<()> {
    let config = crate::parse_plugin_config::<ApiSignatureConfig>(args)?;
    validate_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn require_body_sha256_defaults_to_true() {
        let config = ApiSignatureConfig {
            clock_skew_seconds: None,
            algorithm: ApiSignatureAlgorithm::HmacSha256,
            app_secrets: HashMap::new(),
            public_keys: HashMap::new(),
            require_body_sha256: None,
            max_body_buffer_bytes: None,
        };
        assert!(require_body_sha256(&config));
        let explicit_false = ApiSignatureConfig {
            require_body_sha256: Some(false),
            ..config
        };
        assert!(!require_body_sha256(&explicit_false));
    }

    #[test]
    fn algorithm_defaults_to_hmac_sm3() {
        let config: ApiSignatureConfig =
            serde_json::from_value(serde_json::json!({ "app_secrets": { "ak": "sk" } })).unwrap();
        assert_eq!(config.algorithm, ApiSignatureAlgorithm::HmacSm3);
        assert_eq!(
            ApiSignatureAlgorithm::default(),
            ApiSignatureAlgorithm::HmacSm3
        );
    }
}
