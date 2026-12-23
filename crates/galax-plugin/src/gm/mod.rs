//! 应用层国密算法适配模块（SM2 / SM3 / HMAC-SM3 / SM4-CBC / SM4-GCM 与国密 JWT 验签）。
//!
//! # 设计原理（Why）
//! - 默认编译、零 C 依赖冲突，全部密码学原语直接复用同代 RustCrypto 官方实现
//!   （`sm2 0.14` / `sm3 0.5` / `sm4 0.6` / `cbc 0.2` / `aes-gcm 0.11`），严禁手写 GHASH/CTR；
//! - 所有密钥材料与公钥验签器均在插件构造期一次性预编译（[`CompiledSm2VerifyingKey`]、
//!   [`CompiledSm4Cipher`]），热路径零 PEM 解析、零 `Z_A` 重算、零密钥扩展；
//! - 敏感类型脱敏 `Debug` 并在析构时通过 `zeroize` 清零密钥字节。

pub mod jwt;
pub mod sm2;
pub mod sm3;
pub mod sm4;

pub use galax_plugin_schema::jwt::GmJwtAlg;
pub use jwt::{GmJwtKey, GmJwtKeyRef, GmJwtValidation, verify_gm_jwt};
pub use sm2::{CompiledSm2VerifyingKey, DEFAULT_SM2_DIST_ID, verify_sm2_signature};
pub use sm3::{HmacSm3, Sm3Hasher, hmac_sm3, new_hmac_sm3, sm3_digest, verify_hmac_sm3};
pub use sm4::{
    CompiledSm4Cipher, SM4_BLOCK_LEN, SM4_GCM_NONCE_LEN, SM4_GCM_TAG_LEN, Sm4Mode, decode_sm4_key,
    decrypt_field_sm4,
};

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use ::sm2::dsa::signature::Signer;
    use ::sm2::dsa::{Signature as Sm2Signature, SigningKey};
    use ::sm2::pkcs8::{EncodePublicKey, LineEnding};
    use ::sm4::Sm4;
    use base64::Engine;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use cbc::cipher::{BlockCipherEncrypt, KeyInit};
    use galax_model::SecretString;
    use serde_json::{Value, json};

    use super::*;

    fn encode_hex(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0x0F) as usize] as char);
        }
        s
    }

    #[test]
    fn sm3_matches_standard_vector_and_hmac_verifies() {
        // GM/T 0004-2012 标准测试向量："abc"
        let digest = sm3_digest(b"abc");
        assert_eq!(
            encode_hex(&digest),
            "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0"
        );
        let mac = hmac_sm3(b"secret-key-12345", b"payload").unwrap();
        assert!(verify_hmac_sm3(b"secret-key-12345", b"payload", &mac).is_ok());
        assert!(verify_hmac_sm3(b"wrong-key-123456", b"payload", &mac).is_err());
    }

    #[test]
    fn sm4_compiled_cipher_roundtrip_tamper_and_debug_mask() {
        let cipher =
            CompiledSm4Cipher::from_secret_str("0123456789abcdeffedcba9876543210").unwrap();
        let dbg = format!("{cipher:?}");
        assert!(!dbg.contains("01234567"), "Debug 输出不得泄漏 SM4 密钥材料");

        for plaintext in [
            b"".as_slice(),
            b"a",
            b"0123456789abcdef",
            b"galax-guomi-secret-payload-2026-multi-block-data!",
        ] {
            let gcm_enc = cipher.encrypt_field(Sm4Mode::Gcm, plaintext).unwrap();
            let gcm_dec = cipher.decrypt_field(Sm4Mode::Gcm, &gcm_enc).unwrap();
            assert_eq!(gcm_dec, plaintext);

            let mut raw = STANDARD.decode(&gcm_enc).unwrap();
            let last = raw.len() - 1;
            raw[last] ^= 0x01;
            assert!(
                cipher
                    .decrypt_field(Sm4Mode::Gcm, &STANDARD.encode(&raw))
                    .is_err()
            );

            let cbc_enc = cipher.encrypt_field(Sm4Mode::Cbc, plaintext).unwrap();
            let cbc_dec = cipher.decrypt_field(Sm4Mode::Cbc, &cbc_enc).unwrap();
            assert_eq!(cbc_dec, plaintext);
        }

        // 非空 AAD 篡改校验
        let nonce = [0x42u8; SM4_GCM_NONCE_LEN];
        let ct = cipher
            .encrypt_gcm(&nonce, b"aad-v1", b"secret-msg")
            .unwrap();
        assert_eq!(
            cipher.decrypt_gcm(&nonce, b"aad-v1", &ct).unwrap(),
            b"secret-msg"
        );
        assert!(cipher.decrypt_gcm(&nonce, b"aad-v2", &ct).is_err());
    }

    #[test]
    fn sm4_gcm_matches_nist_sp800_38d_reference() {
        let key = decode_sm4_key("0123456789abcdeffedcba9876543210").unwrap();
        let cipher_raw = Sm4::new((&key).into());
        let mut h_block = [0u8; 16];
        cipher_raw.encrypt_block((&mut h_block).into());
        let h = u128::from_be_bytes(h_block);

        let compiled = CompiledSm4Cipher::from_raw_key(key);
        let nonce = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
        ];
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(&nonce);
        j0[15] = 1;
        let mut s = j0;
        cipher_raw.encrypt_block((&mut s).into());

        let ct_and_tag = compiled
            .encrypt_gcm(
                &nonce,
                b"non-aligned-aad-spanning-two-blocks-12345",
                b"non-aligned-plaintext-spanning-multiple-sm4-gcm-blocks-xyz!",
            )
            .unwrap();
        let (ct, tag) = ct_and_tag.split_at(ct_and_tag.len() - SM4_GCM_TAG_LEN);
        let expected_ghash =
            ghash_ref(h, b"non-aligned-aad-spanning-two-blocks-12345", ct).to_be_bytes();
        let mut expected_tag = [0u8; 16];
        for i in 0..16 {
            expected_tag[i] = expected_ghash[i] ^ s[i];
        }
        assert_eq!(tag, &expected_tag);
    }

    fn ghash_mul_bitwise_ref(x: u128, y: u128) -> u128 {
        const R: u128 = 0xe100_0000_0000_0000_0000_0000_0000_0000;
        let mut z = 0u128;
        let mut v = y;
        for i in 0..128 {
            if (x >> (127 - i)) & 1 == 1 {
                z ^= v;
            }
            v = if v & 1 == 0 { v >> 1 } else { (v >> 1) ^ R };
        }
        z
    }

    fn ghash_ref(h: u128, aad: &[u8], ct: &[u8]) -> u128 {
        let mut y = 0u128;
        for chunk in aad.chunks(16) {
            let mut block = [0u8; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            y = ghash_mul_bitwise_ref(y ^ u128::from_be_bytes(block), h);
        }
        for chunk in ct.chunks(16) {
            let mut block = [0u8; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            y = ghash_mul_bitwise_ref(y ^ u128::from_be_bytes(block), h);
        }
        let len_block =
            (((aad.len() as u64) * 8) as u128) << 64 | (((ct.len() as u64) * 8) as u128);
        ghash_mul_bitwise_ref(y ^ len_block, h)
    }

    #[test]
    fn sm2_compiled_key_and_gm_jwt_verification_work() {
        let sk = SigningKey::from_slice(DEFAULT_SM2_DIST_ID, &[7u8; 32]).unwrap();
        let pem = sk
            .verifying_key()
            .to_public_key_pem(LineEnding::LF)
            .unwrap();
        let compiled_vk = CompiledSm2VerifyingKey::from_pem(&pem).unwrap();

        let msg = b"api-signature-test";
        let sig: Sm2Signature = sk.sign(msg);
        assert!(compiled_vk.verify(msg, &sig.to_der().to_bytes()).is_ok());
        assert!(compiled_vk.verify(msg, &sig.to_bytes()).is_ok());
        let norm_from_der = compiled_vk
            .verify_parts_normalized(&[b"api-", b"signature-test"], &sig.to_der().to_bytes())
            .unwrap();
        let norm_from_raw = compiled_vk
            .verify_parts_normalized(&[b"api-", b"signature-test"], &sig.to_bytes())
            .unwrap();
        assert_eq!(
            norm_from_der, norm_from_raw,
            "DER 与裸 r||s 规范化结果必须一致"
        );
        assert!(
            compiled_vk
                .verify(b"tampered", &sig.to_der().to_bytes())
                .is_err()
        );

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let payload = json!({
            "sub": "alice",
            "iss": "https://idp.gm.local",
            "aud": "galax",
            "exp": now + 300,
        });
        let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let opts = GmJwtValidation {
            issuer: Some("https://idp.gm.local"),
            audience: Some("galax"),
            leeway_seconds: 60,
            require_exp: true,
        };

        let h_sm2 = URL_SAFE_NO_PAD.encode(r#"{"alg":"SM2","typ":"JWT"}"#);
        let input_s = format!("{h_sm2}.{p_b64}");
        let jwt_sig: Sm2Signature = sk.sign(input_s.as_bytes());
        let jwt_sm2 = format!("{input_s}.{}", URL_SAFE_NO_PAD.encode(jwt_sig.to_bytes()));
        let sm2_key = GmJwtKey::Sm2(compiled_vk);
        let claims = verify_gm_jwt(&jwt_sm2, GmJwtAlg::Sm2, sm2_key.as_ref(), &opts).unwrap();
        assert_eq!(claims.get("sub").and_then(Value::as_str), Some("alice"));

        let h_hsm3 = URL_SAFE_NO_PAD.encode(r#"{"alg":"HSM3","typ":"JWT"}"#);
        let input_h = format!("{h_hsm3}.{p_b64}");
        let mac = hmac_sm3(b"super-strong-sm3-secret", input_h.as_bytes()).unwrap();
        let jwt_hsm3 = format!("{input_h}.{}", URL_SAFE_NO_PAD.encode(mac));
        let hsm3_key = GmJwtKey::HmacSm3(SecretString::new("super-strong-sm3-secret"));
        let claims_h =
            verify_gm_jwt(&jwt_hsm3, GmJwtAlg::HmacSm3, hsm3_key.as_ref(), &opts).unwrap();
        assert_eq!(claims_h.get("sub").and_then(Value::as_str), Some("alice"));

        // 算法混淆攻击必须拒绝
        assert!(verify_gm_jwt(&jwt_sm2, GmJwtAlg::HmacSm3, hsm3_key.as_ref(), &opts).is_err());
        assert!(verify_gm_jwt(&jwt_hsm3, GmJwtAlg::Sm2, sm2_key.as_ref(), &opts).is_err());

        // 未知 crit 扩展必须拒绝
        let h_crit = URL_SAFE_NO_PAD.encode(r#"{"alg":"HSM3","crit":["exp"]}"#);
        let input_c = format!("{h_crit}.{p_b64}");
        let mac_c = hmac_sm3(b"super-strong-sm3-secret", input_c.as_bytes()).unwrap();
        let jwt_crit = format!("{input_c}.{}", URL_SAFE_NO_PAD.encode(mac_c));
        assert!(verify_gm_jwt(&jwt_crit, GmJwtAlg::HmacSm3, hsm3_key.as_ref(), &opts).is_err());

        // 字符串类型 exp 即使 require_exp = false 也必须拒绝
        let bad_exp = URL_SAFE_NO_PAD.encode(
            r#"{"sub":"alice","iss":"https://idp.gm.local","aud":"galax","exp":"9999999999"}"#,
        );
        let input_b = format!("{h_hsm3}.{bad_exp}");
        let mac_b = hmac_sm3(b"super-strong-sm3-secret", input_b.as_bytes()).unwrap();
        let jwt_bad_exp = format!("{input_b}.{}", URL_SAFE_NO_PAD.encode(mac_b));
        let opts_relaxed = GmJwtValidation {
            require_exp: false,
            ..opts
        };
        assert!(
            verify_gm_jwt(
                &jwt_bad_exp,
                GmJwtAlg::HmacSm3,
                hsm3_key.as_ref(),
                &opts_relaxed
            )
            .is_err()
        );
    }
}
