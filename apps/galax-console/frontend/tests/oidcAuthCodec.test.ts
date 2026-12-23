import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  createDefaultOidcAuthState,
  decodeOidcAuthObject,
  encodeOidcAuthObject,
} from '../src/views/plugin/components/oidcAuthCodec.ts';

describe('oidcAuthCodec', () => {
  it('支持 Redis 会话存储与 Claims 映射往返编解码', () => {
    const state = createDefaultOidcAuthState();
    decodeOidcAuthObject(state, {
      issuer: 'https://idp.example.com',
      client_id: 'galax',
      client_secret: 'secret-value',
      redirect_uri: 'https://app.example.com/__galax/oidc/callback',
      session_secret: '0123456789abcdef0123456789abcdef',
      session_store: { type: 'redis', namespace: 'corp', timeout_ms: 80 },
      inject_claims: { sub: 'X-User-Id' },
      sm2_public_key: '-----BEGIN PUBLIC KEY-----\nSM2KEY\n-----END PUBLIC KEY-----',
      exclude_paths: ['/health'],
    });
    const encoded = encodeOidcAuthObject(state);
    assert.deepEqual(encoded.session_store, { type: 'redis', namespace: 'corp', timeout_ms: 80 });
    assert.deepEqual(encoded.inject_claims, { sub: 'X-User-Id' });
    assert.equal(encoded.client_secret, 'secret-value');
    assert.equal(encoded.session_secret, '0123456789abcdef0123456789abcdef');
    assert.equal(
      encoded.sm2_public_key,
      '-----BEGIN PUBLIC KEY-----\nSM2KEY\n-----END PUBLIC KEY-----'
    );
  });
});
