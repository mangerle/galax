//! 国密算法适配器性能回归基准（SM3 / HMAC-SM3 / SM4-GCM / SM2 预编译验签）。

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use galax_plugin::gm::{
    CompiledSm2VerifyingKey, CompiledSm4Cipher, DEFAULT_SM2_DIST_ID, SM4_GCM_NONCE_LEN,
    decode_sm4_key, hmac_sm3, sm3_digest,
};
use sm2::dsa::signature::Signer;
use sm2::dsa::{Signature as Sm2Signature, SigningKey};
use sm2::pkcs8::{EncodePublicKey, LineEnding};

fn gm_crypto_benchmark(c: &mut Criterion) {
    let payload_1k = vec![0xABu8; 1024];
    let sm3_key = b"galax-benchmark-hmac-sm3-key-32b";

    let mut digest_group = c.benchmark_group("gm_sm3");
    digest_group.bench_function("sm3_digest_1kb", |b| {
        b.iter(|| black_box(sm3_digest(black_box(&payload_1k))))
    });
    digest_group.bench_function("hmac_sm3_1kb", |b| {
        b.iter(|| black_box(hmac_sm3(sm3_key, black_box(&payload_1k))))
    });
    digest_group.finish();

    let key = decode_sm4_key("0123456789abcdeffedcba9876543210").expect("解码基准 SM4 密钥失败");
    let cipher = CompiledSm4Cipher::from_raw_key(key);
    let nonce = [0x42u8; SM4_GCM_NONCE_LEN];
    let ct = cipher
        .encrypt_gcm(&nonce, b"aad", &payload_1k)
        .expect("预加密基准载荷失败");

    let mut sm4_group = c.benchmark_group("gm_sm4_gcm");
    sm4_group.bench_function("encrypt_1kb", |b| {
        b.iter(|| black_box(cipher.encrypt_gcm(&nonce, b"aad", black_box(&payload_1k))))
    });
    sm4_group.bench_function("decrypt_1kb", |b| {
        b.iter(|| black_box(cipher.decrypt_gcm(&nonce, b"aad", black_box(&ct))))
    });
    sm4_group.finish();

    let sk =
        SigningKey::from_slice(DEFAULT_SM2_DIST_ID, &[7u8; 32]).expect("构造 SM2 测试私钥失败");
    let pem = sk
        .verifying_key()
        .to_public_key_pem(LineEnding::LF)
        .expect("导出 SM2 公钥 PEM 失败");
    let vk = CompiledSm2VerifyingKey::from_pem(&pem).expect("预编译 SM2 验签器失败");
    let sig: Sm2Signature = sk.sign(&payload_1k);
    let sig_raw = sig.to_bytes();

    c.benchmark_group("gm_sm2")
        .bench_function("verify_precompiled_1kb", |b| {
            b.iter(|| black_box(vk.verify(black_box(&payload_1k), black_box(&sig_raw))))
        });
}

criterion_group!(benches, gm_crypto_benchmark);
criterion_main!(benches);
