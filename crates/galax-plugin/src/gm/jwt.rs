//! 国密 JWT 验签封装（复用 `galax_plugin_schema::jwt::GmJwtAlg` 唯一真源与借用预编译密钥）。

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use galax_model::SecretString;
use galax_plugin_schema::jwt::GmJwtAlg;
use serde_json::Value;

use super::sm2::CompiledSm2VerifyingKey;
use super::sm3::verify_hmac_sm3;

/// 预编译国密 JWT 验签密钥（拥有型，存放在插件状态中）。
#[derive(Clone, Debug)]
pub enum GmJwtKey {
    HmacSm3(SecretString),
    Sm2(CompiledSm2VerifyingKey),
}

impl GmJwtKey {
    /// 获取零克隆的借用视图，供热路径验签使用。
    pub fn as_ref(&self) -> GmJwtKeyRef<'_> {
        match self {
            Self::HmacSm3(secret) => GmJwtKeyRef::HmacSm3(secret),
            Self::Sm2(vk) => GmJwtKeyRef::Sm2(vk),
        }
    }
}

/// 零克隆借用版国密 JWT 验签密钥视图。
#[derive(Clone, Copy, Debug)]
pub enum GmJwtKeyRef<'a> {
    HmacSm3(&'a SecretString),
    Sm2(&'a CompiledSm2VerifyingKey),
}

/// 国密 JWT 声明校验参数。
pub struct GmJwtValidation<'a> {
    pub issuer: Option<&'a str>,
    pub audience: Option<&'a str>,
    pub leeway_seconds: u64,
    pub require_exp: bool,
}

/// 验证国密 JWT（支持 `HMAC-SM3` 与 `SM2-with-SM3`），严格校验 `alg`、`crit`、`exp`、`nbf`、`iss`、`aud`。
///
/// # Errors
/// 格式非法、存在未知 `crit` 扩展、算法不匹配、密钥类型不匹配、验签失败或声明类型/值非法时返回静态中文错误。
pub fn verify_gm_jwt(
    token: &str,
    expected_alg: GmJwtAlg,
    key: GmJwtKeyRef<'_>,
    opts: &GmJwtValidation<'_>,
) -> Result<Value, &'static str> {
    let mut parts = token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("JWT 格式无效");
    };
    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| "JWT Header Base64 解码失败")?;
    let header_json: Value =
        serde_json::from_slice(&header_bytes).map_err(|_| "JWT Header JSON 解析失败")?;
    // 与标准 JWT 路径保持一致：拒绝任何未知关键扩展头（RFC 7515 §4.1.11）
    if header_json.get("crit").is_some() {
        return Err("JWT 包含不支持的 crit 关键扩展头");
    }
    let header_alg = header_json
        .get("alg")
        .and_then(Value::as_str)
        .ok_or("JWT Header 缺少 alg 字段")?;
    if !expected_alg.matches_header_alg(header_alg) {
        return Err("JWT 签名算法不匹配");
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| "JWT 签名 Base64 解码失败")?;
    let signing_input_len = header_b64.len() + 1 + payload_b64.len();
    let signing_input = &token.as_bytes()[..signing_input_len];

    match (expected_alg, key) {
        (GmJwtAlg::HmacSm3, GmJwtKeyRef::HmacSm3(secret)) => {
            verify_hmac_sm3(secret.expose_secret().as_bytes(), signing_input, &sig_bytes)
                .map_err(|_| "JWT HMAC-SM3 签名无效")?;
        }
        (GmJwtAlg::Sm2, GmJwtKeyRef::Sm2(vk)) => {
            vk.verify(signing_input, &sig_bytes)
                .map_err(|_| "JWT SM2 签名无效")?;
        }
        _ => return Err("JWT 算法与验签密钥类型不匹配"),
    }

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| "JWT Payload Base64 解码失败")?;
    let claims: Value =
        serde_json::from_slice(&payload_bytes).map_err(|_| "JWT Payload JSON 解析失败")?;
    validate_jwt_claims(&claims, opts)?;
    Ok(claims)
}

fn validate_jwt_claims(claims: &Value, opts: &GmJwtValidation<'_>) -> Result<(), &'static str> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 严格区分“缺失”与“类型错误”（防止字符串/布尔/负数被静默折叠为 None 绕过校验）
    match claims.get("exp") {
        Some(val) => {
            let exp = val.as_u64().ok_or("JWT exp 声明类型无效")?;
            if now > exp.saturating_add(opts.leeway_seconds) {
                return Err("JWT 已过期");
            }
        }
        None if opts.require_exp => return Err("JWT 缺少 exp 声明"),
        None => {}
    }
    if let Some(val) = claims.get("nbf") {
        let nbf = val.as_u64().ok_or("JWT nbf 声明类型无效")?;
        if now.saturating_add(opts.leeway_seconds) < nbf {
            return Err("JWT 尚未生效");
        }
    }
    if let Some(expected_iss) = opts.issuer
        && claims.get("iss").and_then(Value::as_str) != Some(expected_iss)
    {
        return Err("JWT 签发者 (iss) 无效");
    }
    if let Some(expected_aud) = opts.audience {
        let matched = match claims.get("aud") {
            Some(Value::String(s)) => s == expected_aud,
            Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(expected_aud)),
            _ => false,
        };
        if !matched {
            return Err("JWT 受众 (aud) 无效");
        }
    }
    Ok(())
}
