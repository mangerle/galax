import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  createEmptyTimeoutForm,
  hydrateTimeoutForm,
  serializeTimeoutForm,
} from '../src/utils/upstreamTimeout.ts';

describe('upstreamTimeout 超时表单编解码测试', () => {
  it('空配置关闭覆写开关并清空字段', () => {
    const form = createEmptyTimeoutForm();
    form.connect = 5;
    const state = hydrateTimeoutForm(form, null);
    assert.deepEqual(state, { enabled: false, keepaliveEnabled: false });
    assert.equal(form.connect, undefined);
    assert.equal(serializeTimeoutForm(form, false, false), undefined);
  });

  it('Keepalive 任一字段有效即序列化并推导开启状态', () => {
    const form = createEmptyTimeoutForm();
    const state = hydrateTimeoutForm(form, {
      connect: 3,
      read: 20,
      tcp_keepalive: { interval: 15 },
    });
    assert.equal(state.enabled, true);
    assert.equal(state.keepaliveEnabled, true);
    assert.deepEqual(serializeTimeoutForm(form, true, true), {
      connect: 3,
      read: 20,
      tcp_keepalive: { interval: 15 },
    });
    assert.deepEqual(serializeTimeoutForm(form, true, false), { connect: 3, read: 20 });
  });
});
