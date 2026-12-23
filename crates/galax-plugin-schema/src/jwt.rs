//! Jwt 插件配置类型、展示元数据与纯配置校验。

use std::collections::HashMap;

use jsonwebtoken::{Algorithm, DecodingKey};
use serde::Deserialize;

use crate::{PluginMeta, parse_header_name, parse_plugin_config};

/// JWT 插件配置。
///
/// 从请求头(默认 `Authorization: Bearer <token>`)或 query 参数提取 JWT,
/// 校验签名与标准 claims(`exp`/`nbf` 必校验,`iss`/`aud` 配置即校验),
/// 验证通过后可把指定 claims 注入下游请求头,供上游服务识别调用者身份。
#[derive(Deserialize)]
pub struct JwtConfig {
    /// 签名算法,支持 HS256/384/512、RS256/384/512、ES256/384、PS256/384/512、EdDSA
    pub algorithm: String,
    /// HMAC 算法的共享密钥(HS* 系列必填)
    #[serde(default)]
    pub secret: Option<String>,
    /// RSA/ECDSA 算法的公钥 PEM 文本(RS*/ES*/PS* 系列必填)
    #[serde(default)]
    pub public_key: Option<String>,
    /// 携带 token 的请求头名,默认 `Authorization`
    #[serde(default)]
    pub header_name: Option<String>,
    /// token 前缀,默认 `Bearer `(含末尾空格)
    #[serde(default)]
    pub token_prefix: Option<String>,
    /// 从 query 参数取 token 的参数名,配置则启用 query 取值(默认不启用)
    #[serde(default)]
    pub query_name: Option<String>,
    /// 校验签发者(iss),配置则校验
    #[serde(default)]
    pub issuer: Option<String>,
    /// 校验受众(aud),配置则校验
    #[serde(default)]
    pub audience: Option<String>,
    /// 时钟偏差容忍秒数,用于 exp/nbf 校验,默认 60
    #[serde(default)]
    pub leeway_seconds: Option<u64>,
    /// 是否强制要求 `exp` claim(默认 true,JSON Web Token 规范必填)。
    /// 内部系统间签发的无 exp token(如长期有效的内部凭证)可置 false 放宽;
    /// 对外暴露的 token 不建议关闭。
    #[serde(default = "crate::default_true")]
    pub require_exp: bool,
    /// claim 到下游请求头的映射,如 `{ "sub": "X-Consumer" }`。
    /// 注入前会先清除客户端可能伪造的同名头,防下游被欺骗。
    #[serde(default)]
    pub inject_claims: Option<HashMap<String, String>>,
    /// 验证通过后是否从请求中剥离凭证(默认 `true`,与 ApiKey/BasicAuth 对齐):
    /// `Authorization: Bearer <token>` 或 query 中的 token 原样转发上游会进入
    /// 上游访问日志,且上游可能误用网关侧凭证。
    #[serde(default = "crate::default_true")]
    pub hide_credentials: bool,
}

/// 插件展示元数据。
pub const META: PluginMeta = PluginMeta {
    name: "Jwt",
    title: "JWT 鉴权 (Jwt)",
    description: "校验 JWT 签名与 exp/nbf/iss/aud 声明，支持 HMAC/RSA/ECDSA/EdDSA 全算法，并可将指定 claims 注入下游请求头。",
    category: "auth",
};

/// 解析算法字符串为 jsonwebtoken 的 Algorithm 枚举。
///
/// # Errors
/// 算法名不在支持列表内时返回中文错误。
pub fn parse_algorithm(algorithm: &str) -> anyhow::Result<Algorithm> {
    Ok(match algorithm {
        "HS256" => Algorithm::HS256,
        "HS384" => Algorithm::HS384,
        "HS512" => Algorithm::HS512,
        "RS256" => Algorithm::RS256,
        "RS384" => Algorithm::RS384,
        "RS512" => Algorithm::RS512,
        "ES256" => Algorithm::ES256,
        "ES384" => Algorithm::ES384,
        "PS256" => Algorithm::PS256,
        "PS384" => Algorithm::PS384,
        "PS512" => Algorithm::PS512,
        "EdDSA" => Algorithm::EdDSA,
        other => anyhow::bail!("不支持的 JWT 算法: {}", other),
    })
}

/// 根据算法族构建验签密钥:HMAC 用 secret,RSA/PS 用 RSA 公钥 PEM,ECDSA 用 EC 公钥 PEM。
///
/// # Errors
/// 缺少对应算法所需密钥、HMAC 密钥过短或 PEM 解析失败时返回中文错误。
pub fn build_decoding_key(algorithm: Algorithm, config: &JwtConfig) -> anyhow::Result<DecodingKey> {
    match algorithm {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            let secret = config
                .secret
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("HMAC 算法需要配置 secret"))?;
            // 最小密钥长度:HMAC 弱密钥可被离线爆破(HS256 需 ≥ 256bit 熵,保守下限 128bit)
            if secret.len() < 16 {
                anyhow::bail!("HMAC 算法 secret 长度不足 16 字节,弱密钥可被离线爆破");
            }
            DecodingKey::from_secret(secret.as_bytes())
                .map_err(|e| anyhow::anyhow!("HMAC 密钥无效: {}", e))
        }
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::PS256
        | Algorithm::PS384
        | Algorithm::PS512 => {
            let pem = config
                .public_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("RSA/PS 算法需要配置 public_key (PEM)"))?;
            DecodingKey::from_rsa_pem(pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("RSA 公钥 PEM 解析失败: {}", e))
        }
        Algorithm::ES256 | Algorithm::ES384 => {
            let pem = config
                .public_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("ECDSA 算法需要配置 public_key (PEM)"))?;
            DecodingKey::from_ec_pem(pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("ECDSA 公钥 PEM 解析失败: {}", e))
        }
        Algorithm::EdDSA => {
            let pem = config
                .public_key
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("EdDSA 算法需要配置 public_key (PEM)"))?;
            DecodingKey::from_ed_pem(pem.as_bytes())
                .map_err(|e| anyhow::anyhow!("EdDSA 公钥 PEM 解析失败: {}", e))
        }
        other => anyhow::bail!("不支持的 JWT 算法: {:?}", other),
    }
}

/// 国密 JWT 验签算法（全工程唯一真源）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GmJwtAlg {
    /// 对称 `HMAC-SM3`（对应配置名 `HSM3` / `HMAC-SM3` / `HMAC_SM3`）。
    HmacSm3,
    /// 非对称 `SM2-with-SM3`（对应配置名 `SM2` / `SM2SM3` / `SM2-SM3` / `SM2WITHSM3`）。
    Sm2,
}

impl GmJwtAlg {
    /// 解析 JWT 配置或 Header 中的国密算法名。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "HSM3" | "HMAC-SM3" | "HMAC_SM3" => Some(Self::HmacSm3),
            "SM2" | "SM2SM3" | "SM2-SM3" | "SM2WITHSM3" => Some(Self::Sm2),
            _ => None,
        }
    }

    /// 判断 JWT Header 中的 `alg` 字段是否与期望算法一致（防算法混淆攻击）。
    pub fn matches_header_alg(self, header_alg: &str) -> bool {
        Self::parse(header_alg) == Some(self)
    }
}

/// 纯配置校验：校验算法、验签密钥与 Header 名称合法性（不构造插件实例）。
///
/// # Errors
/// 算法不支持、密钥缺失或过弱、PEM 解析失败、注入 header 名或提取 header 名非法时返回中文错误。
pub fn validate_jwt_config(config: &JwtConfig) -> anyhow::Result<()> {
    if let Some(gm_alg) = GmJwtAlg::parse(&config.algorithm) {
        match gm_alg {
            GmJwtAlg::HmacSm3 => {
                let secret = config
                    .secret
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("HMAC-SM3 JWT 算法需要配置 secret"))?;
                if secret.len() < 16 {
                    anyhow::bail!("HMAC-SM3 JWT secret 长度不足 16 字节");
                }
            }
            GmJwtAlg::Sm2 => {
                let pem = config
                    .public_key
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("SM2 JWT 算法需要配置 public_key (PEM)"))?;
                if !pem.contains("BEGIN PUBLIC KEY") {
                    anyhow::bail!("SM2 JWT public_key 必须为有效的公钥 PEM 文本");
                }
            }
        }
        return validate_jwt_headers(config);
    }
    let algorithm = parse_algorithm(&config.algorithm)?;
    let _ = build_decoding_key(algorithm, config)?;
    validate_jwt_headers(config)
}

fn validate_jwt_headers(config: &JwtConfig) -> anyhow::Result<()> {
    if let Some(inject_claims) = &config.inject_claims {
        for header in inject_claims.values() {
            let _ = parse_header_name(header, "注入 header 名")?;
        }
    }
    if let Some(raw) = &config.header_name {
        let _ = parse_header_name(raw, "JWT 提取 header 名")?;
    }
    Ok(())
}

/// 从 JSON 参数反序列化并校验 Jwt 配置。
///
/// # Errors
/// 配置反序列化失败或语义校验失败时返回中文错误。
pub fn validate_config_args(args: Option<&serde_json::Value>) -> anyhow::Result<()> {
    let config: JwtConfig = parse_plugin_config::<JwtConfig>(args)?;
    validate_jwt_config(&config)
}

inventory::submit! {
    crate::PluginSchema { meta: META, validate: validate_config_args }
}
