//! 国密 SM4 分组加密薄封装（SM4-CBC PKCS#7 与基于 RustCrypto `aes-gcm` 的 SM4-GCM）。
//!
//! # 设计原理（Why）
//! - 严禁手写 CTR / GHASH 等密码学原语：SM4-GCM 直接复用同代 RustCrypto
//!   `AesGcm<Sm4, U12>`（底层复用经审计的 `ctr` + `ghash` 与硬件加速、常量时间标签验证）；
//! - SM4-CBC 直接复用 `cbc::{Encryptor, Decryptor}<Sm4>` 与 PKCS#7 填充；
//! - [`CompiledSm4Cipher`] 在插件构造期一次性完成密钥解码与 `AesGcm<Sm4, U12>` 预编译，
//!   实现脱敏 `Debug` 并在 `Drop` 时清零原始密钥副本。

use std::fmt::{Debug, Formatter, Result as FmtResult};

use aes_gcm::AesGcm;
use aes_gcm::aead::consts::U12;
use aes_gcm::aead::{Aead, KeyInit as AeadKeyInit, Payload};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use cbc::{Decryptor, Encryptor};
use galax_model::url_util::hex_val;
use rand::Rng;
use sm4::Sm4;
use zeroize::Zeroize;

type Sm4CbcEnc = Encryptor<Sm4>;
type Sm4CbcDec = Decryptor<Sm4>;
type Sm4Gcm = AesGcm<Sm4, U12>;

/// SM4 块大小（16 字节）。
pub const SM4_BLOCK_LEN: usize = 16;
/// SM4-GCM 推荐 Nonce 长度（12 字节）。
pub const SM4_GCM_NONCE_LEN: usize = 12;
/// SM4-GCM 认证标签长度（16 字节）。
pub const SM4_GCM_TAG_LEN: usize = 16;

/// 国密 SM4 对称加密模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sm4Mode {
    Gcm,
    Cbc,
}

/// 预编译 SM4 密钥上下文（构造期完成密钥解码与 GCM 预计算，析构时清零密钥字节）。
#[derive(Clone)]
pub struct CompiledSm4Cipher {
    raw_key: [u8; 16],
    gcm: Sm4Gcm,
}

impl Drop for CompiledSm4Cipher {
    fn drop(&mut self) {
        self.raw_key.zeroize();
    }
}

impl Debug for CompiledSm4Cipher {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("CompiledSm4Cipher(******)")
    }
}

impl CompiledSm4Cipher {
    /// 从 16 字节原始密钥预编译 SM4-GCM / SM4-CBC 上下文。
    pub fn from_raw_key(key: [u8; 16]) -> Self {
        let gcm = Sm4Gcm::new((&key).into());
        Self { raw_key: key, gcm }
    }

    /// 从 32 位 hex 或 Base64 字符串解码并预编译 SM4 上下文。
    ///
    /// # Errors
    /// 密钥格式或长度非法时返回中文错误。
    pub fn from_secret_str(raw: &str) -> Result<Self, String> {
        decode_sm4_key(raw).map(Self::from_raw_key)
    }

    /// 使用官方 `cbc::Encryptor<Sm4>` 执行 SM4-CBC（PKCS#7 填充）加密。
    ///
    /// # Errors
    /// 底层填充失败时返回中文错误。
    pub fn encrypt_cbc(&self, iv: &[u8; 16], plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let cipher = Sm4CbcEnc::new((&self.raw_key).into(), iv.into());
        let pad_len = SM4_BLOCK_LEN - (plaintext.len() % SM4_BLOCK_LEN);
        let mut buf = vec![0u8; plaintext.len().saturating_add(pad_len)];
        buf[..plaintext.len()].copy_from_slice(plaintext);
        cipher
            .encrypt_padded::<Pkcs7>(&mut buf, plaintext.len())
            .map(<[u8]>::to_vec)
            .map_err(|_| "SM4-CBC 加密填充失败".to_string())
    }

    /// 使用官方 `cbc::Decryptor<Sm4>` 执行 SM4-CBC（PKCS#7 去填充）解密。
    ///
    /// # Errors
    /// 密文长度非法或 PKCS#7 填充校验失败时返回中文错误。
    pub fn decrypt_cbc(&self, iv: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(SM4_BLOCK_LEN) {
            return Err("SM4-CBC 密文长度必须是 16 字节的非零整数倍".to_string());
        }
        let cipher = Sm4CbcDec::new((&self.raw_key).into(), iv.into());
        let mut buf = ciphertext.to_vec();
        cipher
            .decrypt_padded::<Pkcs7>(&mut buf)
            .map(<[u8]>::to_vec)
            .map_err(|_| "SM4-CBC 解密或填充校验失败".to_string())
    }

    /// 使用预编译 `AesGcm<Sm4, U12>` 执行 SM4-GCM 加密并附加 16 字节认证标签。
    ///
    /// # Errors
    /// 底层 AEAD 加密失败时返回中文错误。
    pub fn encrypt_gcm(
        &self,
        nonce: &[u8; SM4_GCM_NONCE_LEN],
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, String> {
        self.gcm
            .encrypt(
                nonce.into(),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| "SM4-GCM 加密失败".to_string())
    }

    /// 使用预编译 `AesGcm<Sm4, U12>` 执行 SM4-GCM 认证解密。
    ///
    /// # Errors
    /// 密文长度不足或认证标签校验失败时返回中文错误。
    pub fn decrypt_gcm(
        &self,
        nonce: &[u8; SM4_GCM_NONCE_LEN],
        aad: &[u8],
        ciphertext_with_tag: &[u8],
    ) -> Result<Vec<u8>, String> {
        if ciphertext_with_tag.len() < SM4_GCM_TAG_LEN {
            return Err("SM4-GCM 密文长度不足 16 字节认证标签".to_string());
        }
        self.gcm
            .decrypt(
                nonce.into(),
                Payload {
                    msg: ciphertext_with_tag,
                    aad,
                },
            )
            .map_err(|_| "SM4-GCM 认证标签校验失败".to_string())
    }

    /// 字段/Header 级 SM4 加密封装（输出 `Base64(nonce/iv || ciphertext[|| tag])`）。
    ///
    /// # Errors
    /// 底层加解密或填充失败时返回中文错误。
    pub fn encrypt_field(&self, mode: Sm4Mode, plaintext: &[u8]) -> Result<String, String> {
        match mode {
            Sm4Mode::Gcm => {
                let mut nonce = [0u8; SM4_GCM_NONCE_LEN];
                rand::rng().fill_bytes(&mut nonce);
                let ct = self.encrypt_gcm(&nonce, b"", plaintext)?;
                let mut buf = Vec::with_capacity(SM4_GCM_NONCE_LEN + ct.len());
                buf.extend_from_slice(&nonce);
                buf.extend_from_slice(&ct);
                Ok(STANDARD.encode(buf))
            }
            Sm4Mode::Cbc => {
                let mut iv = [0u8; SM4_BLOCK_LEN];
                rand::rng().fill_bytes(&mut iv);
                let ct = self.encrypt_cbc(&iv, plaintext)?;
                let mut buf = Vec::with_capacity(SM4_BLOCK_LEN + ct.len());
                buf.extend_from_slice(&iv);
                buf.extend_from_slice(&ct);
                Ok(STANDARD.encode(buf))
            }
        }
    }

    /// 字段/Header 级 SM4 解密封装（输入标准或 URL-safe Base64）。
    ///
    /// # Errors
    /// Base64 解码失败、长度不足或解密/认证标签校验失败时返回中文错误。
    pub fn decrypt_field(&self, mode: Sm4Mode, encoded: &str) -> Result<Vec<u8>, String> {
        let raw = STANDARD
            .decode(encoded.trim())
            .or_else(|_| URL_SAFE_NO_PAD.decode(encoded.trim()))
            .map_err(|err| format!("SM4 密文 Base64 解码失败: {err}"))?;
        match mode {
            Sm4Mode::Gcm => {
                if raw.len() < SM4_GCM_NONCE_LEN + SM4_GCM_TAG_LEN {
                    return Err("SM4-GCM 编码载荷长度不足".to_string());
                }
                let nonce: [u8; SM4_GCM_NONCE_LEN] = raw[..SM4_GCM_NONCE_LEN]
                    .try_into()
                    .map_err(|_| "提取 SM4-GCM Nonce 失败".to_string())?;
                self.decrypt_gcm(&nonce, b"", &raw[SM4_GCM_NONCE_LEN..])
            }
            Sm4Mode::Cbc => {
                if raw.len() < SM4_BLOCK_LEN * 2 {
                    return Err("SM4-CBC 编码载荷长度不足".to_string());
                }
                let iv: [u8; SM4_BLOCK_LEN] = raw[..SM4_BLOCK_LEN]
                    .try_into()
                    .map_err(|_| "提取 SM4-CBC IV 失败".to_string())?;
                self.decrypt_cbc(&iv, &raw[SM4_BLOCK_LEN..])
            }
        }
    }
}

/// 解码 SM4 16 字节密钥（支持 32 位十六进制字符串或 Base64 编码）。
///
/// # Errors
/// 既非合法 32 字符 hex 也非解码后为 16 字节的 Base64 时返回中文错误。
pub fn decode_sm4_key(raw: &str) -> Result<[u8; 16], String> {
    let trimmed = raw.trim();
    if trimmed.len() == 32 && trimmed.bytes().all(|b| hex_val(b).is_some()) {
        let mut key = [0u8; 16];
        let bytes = trimmed.as_bytes();
        for i in 0..16 {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i * 2]), hex_val(bytes[i * 2 + 1])) {
                key[i] = (hi << 4) | lo;
            }
        }
        return Ok(key);
    }
    let decoded = STANDARD
        .decode(trimmed)
        .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed))
        .map_err(|err| format!("SM4 密钥必须为 32 位 hex 或 16 字节 Base64: {err}"))?;
    decoded
        .as_slice()
        .try_into()
        .map_err(|_| format!("SM4 密钥长度必须为 16 字节，实际 {} 字节", decoded.len()))
}

/// 一次性字段级 SM4 解密辅助（仅用于外部测试/工具验证；热路径请复用 [`CompiledSm4Cipher`]）。
///
/// # Errors
/// Base64 解码、长度校验或解密失败时返回中文错误。
pub fn decrypt_field_sm4(mode: Sm4Mode, key: &[u8; 16], encoded: &str) -> Result<Vec<u8>, String> {
    CompiledSm4Cipher::from_raw_key(*key).decrypt_field(mode, encoded)
}
