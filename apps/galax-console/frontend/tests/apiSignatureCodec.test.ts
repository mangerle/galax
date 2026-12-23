import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  createDefaultApiSignatureState,
  decodeApiSignatureObject,
  digestHeaderLabel,
  encodeApiSignatureObject,
} from '../src/views/plugin/components/apiSignatureCodec.ts';

describe('apiSignatureCodec', () => {
  it('默认算法为 hmac_sm3 并使用 X-Body-Sm3', () => {
    const state = createDefaultApiSignatureState();
    assert.equal(state.algorithm, 'hmac_sm3');
    assert.equal(digestHeaderLabel(state.algorithm), 'X-Body-Sm3');
    decodeApiSignatureObject(state, {
      app_secrets: { app1: 'secret1' },
    });
    const encoded = encodeApiSignatureObject(state);
    assert.equal(encoded.algorithm, 'hmac_sm3');
    assert.deepEqual(encoded.app_secrets, { app1: 'secret1' });
    assert.equal('public_keys' in encoded, false);
  });

  it('sm2 模式编解码 public_keys 并切换摘要头提示', () => {
    const state = createDefaultApiSignatureState();
    decodeApiSignatureObject(state, {
      algorithm: 'sm2',
      public_keys: { gov: '-----BEGIN PUBLIC KEY-----\nABC\n-----END PUBLIC KEY-----' },
    });
    assert.equal(digestHeaderLabel(state.algorithm), 'X-Body-Sm3');
    const encoded = encodeApiSignatureObject(state);
    assert.equal(encoded.algorithm, 'sm2');
    assert.deepEqual(encoded.public_keys, {
      gov: '-----BEGIN PUBLIC KEY-----\nABC\n-----END PUBLIC KEY-----',
    });
    assert.equal('app_secrets' in encoded, false);
  });

  it('显式 hmac_sha256 模式使用 X-Body-Sha256', () => {
    assert.equal(digestHeaderLabel('hmac_sha256'), 'X-Body-Sha256');
  });
});
