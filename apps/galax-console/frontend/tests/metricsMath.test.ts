import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { calculateRate } from '../src/utils/metricsMath.ts';

describe('metricsMath 监控速率计算测试', () => {
  it('按累计计数差与时间差计算每秒速率', () => {
    assert.equal(calculateRate(120, 100, 2000), 10);
    assert.equal(calculateRate(50, 20, 1000), 30);
    assert.equal(calculateRate(10, 10, 5000), 0);
  });

  it('计数回退按零速率处理，时间差非法返回 null', () => {
    assert.equal(calculateRate(5, 10, 1000), 0);
    assert.equal(calculateRate(10, 5, 0), null);
    assert.equal(calculateRate(10, 5, -100), null);
    assert.equal(calculateRate(Number.NaN, 5, 1000), null);
  });
});
