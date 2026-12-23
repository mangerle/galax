//! 国密 SM3 摘要与 HMAC-SM3 消息认证码辅助。

use hmac::{Hmac, KeyInit, Mac};
use sm3::{Digest, Sm3};

/// 流式 SM3 哈希计算器（供请求体分块摘要校验复用）。
pub use sm3::Sm3 as Sm3Hasher;

/// 流式 HMAC-SM3 计算器。
pub type HmacSm3 = Hmac<Sm3>;

/// 计算单段字节的 SM3 摘要（32 字节）。
pub fn sm3_digest(data: &[u8]) -> [u8; 32] {
    Sm3::digest(data).into()
}

/// 构造流式 HMAC-SM3 计算器（支持零堆分配分块 `update`）。
///
/// # Errors
/// 密钥初始化失败时返回中文错误。
pub fn new_hmac_sm3(key: &[u8]) -> Result<HmacSm3, String> {
    HmacSm3::new_from_slice(key).map_err(|err| format!("初始化 HMAC-SM3 密钥失败: {err}"))
}

/// 计算 HMAC-SM3 消息认证码（32 字节）。
///
/// # Errors
/// 密钥初始化失败时返回中文错误。
pub fn hmac_sm3(key: &[u8], data: &[u8]) -> Result<[u8; 32], String> {
    let mut mac = new_hmac_sm3(key)?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().into())
}

/// 常量时间验证 HMAC-SM3 消息认证码。
///
/// # Errors
/// 密钥初始化失败或 MAC 不匹配时返回中文错误。
pub fn verify_hmac_sm3(key: &[u8], data: &[u8], expected: &[u8]) -> Result<(), String> {
    let mut mac = new_hmac_sm3(key)?;
    mac.update(data);
    mac.verify_slice(expected)
        .map_err(|_| "HMAC-SM3 验签失败".to_string())
}
