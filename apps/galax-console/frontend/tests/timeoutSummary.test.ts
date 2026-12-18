import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { summarizeKeepalive, summarizeTimeout } from '../src/utils/timeoutSummary.ts';

describe('timeoutSummary 只读超时摘要测试', () => {
  it('无超时配置时返回继承默认，已配置字段按读顺序拼接', () => {
    assert.equal(summarizeTimeout(null), '继承全局默认配置');
    assert.equal(summarizeTimeout(undefined), '继承全局默认配置');
    assert.equal(summarizeTimeout({}), '继承全局默认配置');
    assert.equal(
      summarizeTimeout({ connect: 3, read: 30, idle: 60 }),
      '建连 3 秒 / 读 30 秒 / 空闲 60 秒'
    );
  });

  it('Keepalive 摘要覆盖未启用与部分字段配置', () => {
    assert.equal(summarizeKeepalive(null), '未启用');
    assert.equal(summarizeKeepalive({ connect: 3 }), '未启用');
    assert.equal(summarizeKeepalive({ tcp_keepalive: { idle: 60, interval: 10 } }), '空闲 60 秒 / 间隔 10 秒');
    assert.equal(
      summarizeKeepalive({ tcp_keepalive: { idle: 60, interval: 10, count: 3 } }),
      '空闲 60 秒 / 间隔 10 秒 / 最大失败 3 次'
    );
  });
});
