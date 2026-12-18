import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { summarizeInstanceHealth } from '../src/utils/serviceSummary.ts';
import type { ServiceInstanceSummary } from '../src/types/console.ts';

function makeInstance(healthy: boolean): ServiceInstanceSummary {
  return {
    ip: '127.0.0.1',
    port: 8080,
    weight: 1,
    healthy,
    protocol: 'http',
    metadata: {},
  };
}

describe('serviceSummary 服务实例健康摘要测试', () => {
  it('无实例与缺省值返回中性状态', () => {
    assert.deepEqual(summarizeInstanceHealth(undefined), { text: '无实例', tone: 'neutral' });
    assert.deepEqual(summarizeInstanceHealth([]), { text: '无实例', tone: 'neutral' });
  });

  it('全部健康返回成功色，部分健康返回告警色，全部异常返回危险色', () => {
    assert.deepEqual(summarizeInstanceHealth([makeInstance(true), makeInstance(true)]), {
      text: '2/2 健康',
      tone: 'success',
    });
    assert.deepEqual(summarizeInstanceHealth([makeInstance(true), makeInstance(false)]), {
      text: '1/2 健康',
      tone: 'warning',
    });
    assert.deepEqual(summarizeInstanceHealth([makeInstance(false), makeInstance(false)]), {
      text: '0/2 健康',
      tone: 'danger',
    });
  });
});
