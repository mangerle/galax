import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  createDefaultRateLimitState,
  decodeRateLimitObject,
  encodeRateLimitObject,
  validateRateLimitKeyFields,
} from '../src/views/plugin/components/rateLimitCodec.ts';

describe('rateLimitCodec', () => {
  it('支持 Redis Queueing 与 Expr 配置往返编解码', () => {
    const state = createDefaultRateLimitState();
    decodeRateLimitObject(state, {
      algorithm: { type: 'TokenBucket', capacity: 50, refill_rate: 20 },
      key: { type: 'Expr', expr: 'request.header["X-Tenant"]' },
      behavior: { type: 'queueing', max_wait_ms: 200, max_waiting: 64 },
      storage: {
        type: 'redis',
        namespace: 'orders',
        timeout_ms: 50,
        failure_policy: 'fail_closed',
        mode: { type: 'exact' },
      },
      rejected_status: 429,
      rejected_message: '{"err":"limited"}',
    });

    assert.deepEqual(encodeRateLimitObject(state), {
      algorithm: { type: 'TokenBucket', capacity: 50, refill_rate: 20 },
      key: { type: 'Expr', expr: 'request.header["X-Tenant"]' },
      behavior: { type: 'queueing', max_wait_ms: 200, max_waiting: 64 },
      storage: {
        type: 'redis',
        namespace: 'orders',
        timeout_ms: 50,
        failure_policy: 'fail_closed',
        mode: { type: 'exact' },
      },
      rejected_status: 429,
      rejected_message: '{"err":"limited"}',
    });
  });

  it('校验 XFF 可信代理与空 Key 输入', () => {
    const state = createDefaultRateLimitState();
    state.key_type = 'Ip';
    state.trust_x_forwarded_for = true;
    assert.ok(validateRateLimitKeyFields(state)?.includes('可信代理'));

    state.trusted_proxies = ['10.0.0.0/8'];
    assert.equal(validateRateLimitKeyFields(state), null);

    state.key_type = 'Header';
    state.key_header_name = '  ';
    assert.ok(validateRateLimitKeyFields(state));

    state.key_type = 'Expr';
    state.key_expr = '';
    assert.ok(validateRateLimitKeyFields(state));
  });
});
