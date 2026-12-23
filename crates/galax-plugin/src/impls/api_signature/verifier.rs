//! API 签名强类型验签后端与唯一真源规范待签名串构建器。

use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use galax_model::SecretString;
use galax_model::url_util::hex_val;
use galax_plugin_schema::api_signature::{ApiSignatureAlgorithm, ApiSignatureConfig};
use hmac::{Hmac, KeyInit, Mac};
use http::HeaderMap;
use http::header::{HOST, HeaderName};
use pingora::proxy::Session;
use sha2::{Digest as ShaDigest, Sha256};
use sm3::Digest as Sm3Digest;

use crate::context::{PluginCtx, RequestInfo};
use crate::gm::{CompiledSm2VerifyingKey, Sm3Hasher, new_hmac_sm3, sm3_digest};
use crate::impls::original_query;
use crate::traits::PluginAction;

type HmacSha256 = Hmac<Sha256>;

/// 标准与国密请求体摘要头名。
static X_BODY_SHA256_HEADER: HeaderName = HeaderName::from_static("x-body-sha256");
static X_BODY_SM3: HeaderName = HeaderName::from_static("x-body-sm3");

/// SM2 签名解码后最大允许字节数（裸 `r||s` 固定 64B，ASN.1 DER 上限约 72~73B）。
const MAX_SM2_SIG_RAW_BYTES: usize = 80;
/// SM2 编码签名文本最大允许字符数（160 hex 字符或 <= 112 Base64 字符）。
const MAX_SM2_SIG_ENCODED_LEN: usize = 160;

/// 请求级流式摘要校验状态（由请求级共享缓冲器统一纳入全局 `BodyMemoryBudget` 管控）。
pub(crate) enum BodyDigestState {
    Sha256(Sha256),
    Sm3(Sm3Hasher),
}

impl BodyDigestState {
    pub(super) fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha256(h) => ShaDigest::update(h, data),
            Self::Sm3(h) => Sm3Digest::update(h, data),
        }
    }

    pub(super) fn finalize(self) -> [u8; 32] {
        match self {
            Self::Sha256(h) => ShaDigest::finalize(h).into(),
            Self::Sm3(h) => Sm3Digest::finalize(h).into(),
        }
    }
}

/// 规范化待签名切片集合（栈数组唯一真源，同时喂给 HMAC-SHA256 / HMAC-SM3 / SM2，零堆分配）。
pub(super) struct SigningParts<'a> {
    parts: [&'a [u8]; 13],
    len: usize,
}

impl<'a> SigningParts<'a> {
    pub(super) fn build(
        session: &'a Session,
        ctx: &'a PluginCtx,
        app_key: &'a str,
        timestamp_str: &'a str,
        body_digest_hex: Option<&'a str>,
    ) -> Self {
        let req_header = session.req_header();
        let req_uri = &req_header.uri;
        let sign_path = ctx.original_path().unwrap_or(req_uri.path());
        let sign_query = original_query(ctx).unwrap_or(req_uri.query().unwrap_or(""));
        let host = req_header
            .headers
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let mut parts: [&'a [u8]; 13] = [
            app_key.as_bytes(),
            b"\n",
            timestamp_str.as_bytes(),
            b"\n",
            req_header.method.as_str().as_bytes(),
            b"\n",
            host.as_bytes(),
            b"\n",
            sign_path.as_bytes(),
            b"\n",
            sign_query.as_bytes(),
            b"\n",
            b"",
        ];
        let len = if let Some(digest) = body_digest_hex {
            parts[12] = digest.as_bytes();
            13
        } else {
            11
        };
        Self { parts, len }
    }

    fn as_slice(&self) -> &[&'a [u8]] {
        &self.parts[..self.len]
    }
}

/// 强类型签名验签后端：确保互斥算法与密钥集合在编译期不可非法组合，且 SM2 公钥构造期预编译。
pub(super) enum ApiSignatureVerifier {
    HmacSha256(HashMap<String, SecretString>),
    HmacSm3(HashMap<String, SecretString>),
    Sm2(HashMap<String, CompiledSm2VerifyingKey>),
}

impl ApiSignatureVerifier {
    pub(super) fn from_config(config: &ApiSignatureConfig) -> anyhow::Result<Self> {
        match config.algorithm {
            ApiSignatureAlgorithm::HmacSha256 => Ok(Self::HmacSha256(
                config
                    .app_secrets
                    .iter()
                    .map(|(k, v)| (k.clone(), SecretString::new(v)))
                    .collect(),
            )),
            ApiSignatureAlgorithm::HmacSm3 => Ok(Self::HmacSm3(
                config
                    .app_secrets
                    .iter()
                    .map(|(k, v)| (k.clone(), SecretString::new(v)))
                    .collect(),
            )),
            ApiSignatureAlgorithm::Sm2 => {
                let mut compiled = HashMap::with_capacity(config.public_keys.len());
                for (app_key, pem) in &config.public_keys {
                    let vk = CompiledSm2VerifyingKey::from_pem(pem)
                        .map_err(|msg| anyhow::anyhow!("AppKey [{app_key}] {msg}"))?;
                    compiled.insert(app_key.clone(), vk);
                }
                Ok(Self::Sm2(compiled))
            }
        }
    }

    /// 返回当前算法对应的唯一请求体摘要头名（消除国密模式与 `X-Body-Sha256` 的语义混淆）。
    pub(super) fn digest_header_name(&self) -> &'static HeaderName {
        match self {
            Self::HmacSha256(_) => &X_BODY_SHA256_HEADER,
            Self::HmacSm3(_) | Self::Sm2(_) => &X_BODY_SM3,
        }
    }

    pub(super) fn body_digest_header<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        headers
            .get(self.digest_header_name())
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub(super) fn new_body_digest_state(&self) -> BodyDigestState {
        match self {
            Self::HmacSha256(_) => BodyDigestState::Sha256(Sha256::new()),
            Self::HmacSm3(_) | Self::Sm2(_) => BodyDigestState::Sm3(Sm3Hasher::new()),
        }
    }

    /// 零堆分配流式校验请求签名并返回 32 字节防重放摘要键。
    pub(super) fn verify(
        &self,
        parts: &SigningParts<'_>,
        app_key: &str,
        signature: &str,
    ) -> Result<[u8; 32], PluginAction> {
        match self {
            Self::HmacSha256(secrets) => {
                let secret = lookup_app_entry(secrets, app_key)?;
                let mut mac = HmacSha256::new_from_slice(secret.expose_secret().as_bytes())
                    .map_err(|e| {
                        log::error!("ApiSignature 插件内部错误: 构造 HMAC 失败: {e:?}");
                        PluginAction::reject(500, "Internal Server Error", "网关签名校验初始化失败")
                    })?;
                for chunk in parts.as_slice() {
                    mac.update(chunk);
                }
                let decoded_sig = decode_hmac_signature(signature, app_key)?;
                mac.verify_slice(&decoded_sig)
                    .map_err(|_| reject_invalid_sig(app_key, "HMAC-SHA256"))?;
                Ok(decoded_sig)
            }
            Self::HmacSm3(secrets) => {
                let secret = lookup_app_entry(secrets, app_key)?;
                let mut mac = new_hmac_sm3(secret.expose_secret().as_bytes()).map_err(|err| {
                    log::error!("ApiSignature 插件内部错误: {err}");
                    PluginAction::reject(500, "Internal Server Error", "网关签名校验初始化失败")
                })?;
                for chunk in parts.as_slice() {
                    mac.update(chunk);
                }
                let decoded_sig = decode_hmac_signature(signature, app_key)?;
                mac.verify_slice(&decoded_sig)
                    .map_err(|_| reject_invalid_sig(app_key, "HMAC-SM3"))?;
                Ok(decoded_sig)
            }
            Self::Sm2(keys) => {
                let vk = lookup_app_entry(keys, app_key)?;
                let mut sig_buf = [0u8; MAX_SM2_SIG_RAW_BYTES];
                let sig_len = decode_sm2_sig_into(signature, app_key, &mut sig_buf)?;
                // 使用规范化 64 字节 r||s 计算防重放键，杜绝 DER 与 r||s 编码变形重放
                let normalized_rs = vk
                    .verify_parts_normalized(parts.as_slice(), &sig_buf[..sig_len])
                    .map_err(|_| reject_invalid_sig(app_key, "SM2"))?;
                Ok(sm3_digest(&normalized_rs))
            }
        }
    }
}

fn lookup_app_entry<'a, T>(
    map: &'a HashMap<String, T>,
    app_key: &str,
) -> Result<&'a T, PluginAction> {
    map.get(app_key).ok_or_else(|| {
        log::debug!("ApiSignature 插件拦截: 未识别的 AppKey [app_key={app_key}]");
        PluginAction::reject(401, "Unauthorized", "未识别的 AppKey")
    })
}

fn reject_invalid_sig(app_key: &str, alg: &str) -> PluginAction {
    log::debug!("ApiSignature 插件拦截: {alg} 签名不匹配 [app_key={app_key}]");
    PluginAction::reject(401, "Unauthorized", "API 签名验证不通过")
}

/// 将 64 字符 hex 签名解码为定长 32 字节（零堆分配）。
fn decode_hmac_signature(signature: &str, app_key: &str) -> Result<[u8; 32], PluginAction> {
    let sig_bytes = signature.as_bytes();
    if sig_bytes.len() != 64 {
        log::debug!("ApiSignature 插件拦截: X-Signature 长度无效，AppKey=[{app_key}]");
        return Err(PluginAction::reject(
            401,
            "Unauthorized",
            "API 签名格式无效",
        ));
    }
    let mut decoded_sig = [0u8; 32];
    for i in 0..32 {
        match (hex_val(sig_bytes[i * 2]), hex_val(sig_bytes[i * 2 + 1])) {
            (Some(hi), Some(lo)) => decoded_sig[i] = (hi << 4) | lo,
            _ => {
                log::debug!(
                    "ApiSignature 插件拦截: X-Signature 包含非法 hex 字符，AppKey=[{app_key}]"
                );
                return Err(PluginAction::reject(
                    401,
                    "Unauthorized",
                    "API 签名格式无效",
                ));
            }
        }
    }
    Ok(decoded_sig)
}

/// 栈上解码 SM2 签名（强制限制编码长度与原始字节上限，零堆分配防恶意超长输入 DoS）。
fn decode_sm2_sig_into(
    signature: &str,
    app_key: &str,
    out: &mut [u8; MAX_SM2_SIG_RAW_BYTES],
) -> Result<usize, PluginAction> {
    let trimmed = signature.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SM2_SIG_ENCODED_LEN {
        log::debug!(
            "ApiSignature 插件拦截: SM2 X-Signature 长度非法 ({}), AppKey=[{app_key}]",
            trimmed.len()
        );
        return Err(PluginAction::reject(
            401,
            "Unauthorized",
            "API 签名格式无效",
        ));
    }
    if trimmed.len() >= 128
        && trimmed.len().is_multiple_of(2)
        && trimmed.bytes().all(|b| hex_val(b).is_some())
    {
        let raw_len = trimmed.len() / 2;
        if raw_len > out.len() {
            return Err(PluginAction::reject(
                401,
                "Unauthorized",
                "API 签名格式无效",
            ));
        }
        let bytes = trimmed.as_bytes();
        for i in 0..raw_len {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i * 2]), hex_val(bytes[i * 2 + 1])) {
                out[i] = (hi << 4) | lo;
            }
        }
        return Ok(raw_len);
    }
    STANDARD
        .decode_slice(trimmed, out)
        .or_else(|_| URL_SAFE_NO_PAD.decode_slice(trimmed, out))
        .map_err(|_| {
            log::debug!("ApiSignature 插件拦截: SM2 X-Signature 解码失败，AppKey=[{app_key}]");
            PluginAction::reject(401, "Unauthorized", "API 签名格式无效")
        })
}
