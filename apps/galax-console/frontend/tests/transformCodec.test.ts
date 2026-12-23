import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  decodeSm4Headers,
  decodeTransformOperations,
  encodeSm4Headers,
  encodeTransformOperations,
} from '../src/views/plugin/components/transformCodec.ts';

describe('transformCodec', () => {
  it('支持 sm4_encrypt / sm4_decrypt 字段操作往返编解码', () => {
    const decoded = decodeTransformOperations([
      { action: 'sm4_encrypt', path: '$.user.idCard', mode: 'gcm', key: '0123456789abcdef0123456789abcdef' },
      { action: 'sm4_decrypt', path: '$.token', mode: 'cbc', key: 'fedcba9876543210fedcba9876543210' },
      { action: 'set', path: '$.tag', value: 'v1' },
    ]);
    const encoded = encodeTransformOperations(decoded);
    assert.deepEqual(encoded, [
      { action: 'sm4_encrypt', path: '$.user.idCard', mode: 'gcm', key: '0123456789abcdef0123456789abcdef' },
      { action: 'sm4_decrypt', path: '$.token', mode: 'cbc', key: 'fedcba9876543210fedcba9876543210' },
      { action: 'set', path: '$.tag', value: 'v1' },
    ]);
  });

  it('支持 sm4_headers 往返编解码并过滤空 Header 名', () => {
    const decoded = decodeSm4Headers([
      { name: 'X-Secret', action: 'encrypt', mode: 'gcm', key: '0123456789abcdef0123456789abcdef' },
      { name: '   ', action: 'decrypt', mode: 'cbc', key: 'unused' },
    ]);
    const encoded = encodeSm4Headers(decoded);
    assert.deepEqual(encoded, [
      { name: 'X-Secret', action: 'encrypt', mode: 'gcm', key: '0123456789abcdef0123456789abcdef' },
    ]);
  });
});
