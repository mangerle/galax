//! OIDC 会话与登录事务加解密原语（复用工作区 `aws-lc-rs` AES-256-GCM，零新增加密依赖）。

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use sha2::{Digest, Sha256};

const NONCE_LEN: usize = 12;

/// AES-256-GCM 封装密钥（主密钥经 SHA-256 派生固定 32 字节，兼容任意长度 passphrase）。
pub(super) struct SessionCipher {
    key: LessSafeKey,
}

impl SessionCipher {
    pub(super) fn from_secret(secret: &str) -> Result<Self, String> {
        let derived = Sha256::digest(secret.as_bytes());
        let unbound = UnboundKey::new(&AES_256_GCM, &derived)
            .map_err(|_| "初始化 AES-256-GCM 密钥失败".to_string())?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
        })
    }

    /// 加密明文并输出 `base64url(nonce || ciphertext || tag)`。
    pub(super) fn seal(&self, plaintext: &[u8]) -> Result<String, String> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::rng().fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut in_out = Vec::with_capacity(plaintext.len() + AES_256_GCM.tag_len());
        in_out.extend_from_slice(plaintext);
        self.key
            .seal_in_place_append_tag(nonce, Aad::empty(), &mut in_out)
            .map_err(|_| "加密 OIDC 会话载荷失败".to_string())?;
        let mut out = Vec::with_capacity(NONCE_LEN + in_out.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&in_out);
        Ok(URL_SAFE_NO_PAD.encode(out))
    }

    /// 解密并校验完整性标签；篡改、截断或密钥不匹配均返回错误。
    pub(super) fn open(&self, token: &str) -> Result<Vec<u8>, String> {
        let raw = URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| "解码 OIDC Cookie 失败".to_string())?;
        if raw.len() < NONCE_LEN + AES_256_GCM.tag_len() {
            return Err("OIDC Cookie 载荷长度不足".to_string());
        }
        let nonce_bytes: [u8; NONCE_LEN] = raw[..NONCE_LEN]
            .try_into()
            .map_err(|_| "提取 OIDC Cookie Nonce 失败".to_string())?;
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut ciphertext = raw[NONCE_LEN..].to_vec();
        let plaintext = self
            .key
            .open_in_place(nonce, Aad::empty(), &mut ciphertext)
            .map_err(|_| "OIDC Cookie 解密或认证标签校验失败".to_string())?;
        Ok(plaintext.to_vec())
    }
}

/// 生成高熵 URL 安全随机令牌（用于 `state` / `nonce` / `code_verifier` / Redis `session_id`）。
pub(super) fn random_b64url(num_bytes: usize) -> String {
    let mut bytes = vec![0u8; num_bytes];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// 计算 PKCE `S256` 挑战值：`BASE64URL(SHA256(code_verifier))`。
pub(super) fn pkce_s256_challenge(verifier: &str) -> String {
    let hash = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash)
}
