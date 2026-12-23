//! 国密 SM2 验签器预编译与零 PEM 解析热路径验签。

use std::fmt::{Debug, Formatter, Result as FmtResult};

use sm2::PublicKey as Sm2PublicKey;
use sm2::dsa::signature::{MultipartVerifier, Verifier};
use sm2::dsa::{Signature as Sm2Signature, VerifyingKey as Sm2VerifyingKey};
use sm2::pkcs8::DecodePublicKey;

/// GM/T 0009-2012 推荐的默认 SM2 签名区分标识（User ID）。
pub const DEFAULT_SM2_DIST_ID: &str = "1234567812345678";

/// 构造期预编译的 SM2 公钥验签器（已完成 PEM 解码与 `Z_A` 身份哈希预计算）。
#[derive(Clone)]
pub struct CompiledSm2VerifyingKey {
    inner: Sm2VerifyingKey,
}

impl Debug for CompiledSm2VerifyingKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("CompiledSm2VerifyingKey(..)")
    }
}

impl CompiledSm2VerifyingKey {
    /// 解析 SM2 公钥 PEM 并预计算默认区分标识哈希 `Z_A`。
    ///
    /// # Errors
    /// PEM 格式非法、曲线参数不合法或验签器初始化失败时返回中文错误。
    pub fn from_pem(public_key_pem: &str) -> Result<Self, String> {
        let pub_key = Sm2PublicKey::from_public_key_pem(public_key_pem.trim())
            .map_err(|err| format!("解析 SM2 公钥 PEM 失败: {err}"))?;
        let inner = Sm2VerifyingKey::new(DEFAULT_SM2_DIST_ID, pub_key)
            .map_err(|err| format!("构造 SM2 验签器失败: {err}"))?;
        Ok(Self { inner })
    }

    /// 验证单段消息签名（自动兼容 ASN.1 DER 与 64 字节裸 `r||s` 签名格式）。
    ///
    /// # Errors
    /// 签名格式非法或验签不通过时返回中文错误。
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), String> {
        let sig = parse_sm2_signature(signature)?;
        self.inner
            .verify(message, &sig)
            .map_err(|_| "SM2 签名验证不通过".to_string())
    }

    /// 直接对多段切片流式验签，并返回规范化后的 64 字节 `r||s`（用于防重放键去重，
    /// 彻底消除同一签名在 ASN.1 DER 与裸 `r||s` 两种编码间的重放绕过）。
    ///
    /// # Errors
    /// 签名格式非法或验签不通过时返回中文错误。
    pub fn verify_parts_normalized(
        &self,
        parts: &[&[u8]],
        signature: &[u8],
    ) -> Result<[u8; 64], String> {
        let sig = parse_sm2_signature(signature)?;
        self.inner
            .multipart_verify(parts, &sig)
            .map_err(|_| "SM2 签名验证不通过".to_string())?;
        let raw = sig.to_bytes();
        let mut out = [0u8; 64];
        out.copy_from_slice(&raw);
        Ok(out)
    }
}

fn parse_sm2_signature(signature: &[u8]) -> Result<Sm2Signature, String> {
    if signature.len() == 64 {
        Sm2Signature::from_slice(signature)
            .map_err(|err| format!("解析 SM2 原始 r||s 签名失败: {err}"))
    } else {
        Sm2Signature::from_der(signature).map_err(|err| format!("解析 SM2 DER 签名失败: {err}"))
    }
}

/// 便捷一次性验签接口（高频路径请优先复用 [`CompiledSm2VerifyingKey`]）。
///
/// # Errors
/// 公钥解析失败、签名格式非法或验签不通过时返回中文错误。
pub fn verify_sm2_signature(
    public_key_pem: &str,
    message: &[u8],
    signature: &[u8],
) -> Result<(), String> {
    CompiledSm2VerifyingKey::from_pem(public_key_pem)?.verify(message, signature)
}
