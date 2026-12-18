import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { isNoOnlineNodeError } from '../src/utils/runtimeErrors.ts';

describe('runtimeErrors 无在线节点错误识别测试', () => {
  it('识别控制台无在线节点的 503 明确文案', () => {
    assert.equal(
      isNoOnlineNodeError({
        response: {
          status: 503,
          data: { message: '当前没有在线的网关节点，请稍后重试' },
        },
      }),
      true
    );
  });

  it('节点离线、其他状态码与普通错误不判定为无节点空态', () => {
    assert.equal(
      isNoOnlineNodeError({
        response: { status: 503, data: { message: '网关节点 [10.0.0.1:8000] 当前离线' } },
      }),
      false
    );
    assert.equal(
      isNoOnlineNodeError({
        response: { status: 500, data: { message: '当前没有在线的网关节点' } },
      }),
      false
    );
    assert.equal(isNoOnlineNodeError(new Error('当前没有在线的网关节点')), false);
    assert.equal(isNoOnlineNodeError(null), false);
    assert.equal(isNoOnlineNodeError(undefined), false);
  });
});
