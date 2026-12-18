import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  calculateRate,
  formatCount,
  formatLatencyMs,
  formatMemoryParts,
  formatMemorySize,
  formatPercentNumber,
  formatUsagePercent,
} from '../src/utils/metricsMath.ts';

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

  it('按量级格式化内存容量，非法值返回空字符串', () => {
    assert.equal(formatMemorySize(16 * 1024 ** 3), '16.0 GB');
    assert.equal(formatMemorySize(512 * 1024 ** 2), '512.0 MB');
    assert.equal(formatMemorySize(2048), '2.0 KB');
    assert.equal(formatMemorySize(0), '');
    assert.equal(formatMemorySize(-1), '');
    assert.equal(formatMemorySize(Number.NaN), '');
  });

  it('极小占比保留有效小数位，避免显示为 0.0%', () => {
    assert.equal(formatUsagePercent(0), '0%');
    assert.equal(formatUsagePercent(0.00744), '0.007%');
    assert.equal(formatUsagePercent(0.429), '0.43%');
    assert.equal(formatUsagePercent(2.5), '2.5%');
    assert.equal(formatUsagePercent(100), '100.0%');
    assert.equal(formatUsagePercent(Number.NaN), '0%');
  });

  it('格式化计数与百分比主数值，无样本返回破折号', () => {
    assert.equal(formatCount(12345), '12,345');
    assert.equal(formatCount(-2), '0');
    assert.equal(formatCount(Number.NaN), '0');
    assert.equal(formatPercentNumber(null), '—');
    assert.equal(formatPercentNumber(0), '0.0');
    assert.equal(formatPercentNumber(0.00744), '0.007');
    assert.equal(formatPercentNumber(0.429), '0.43');
    assert.equal(formatPercentNumber(2.5), '2.5');
    assert.equal(formatPercentNumber(100), '100.0');
  });

  it('拆分内存容量与平均耗时的数值和单位', () => {
    assert.deepEqual(formatMemoryParts(16 * 1024 ** 3), { value: '16.00', unit: 'GB' });
    assert.deepEqual(formatMemoryParts(512 * 1024 ** 2), { value: '512.0', unit: 'MB' });
    assert.deepEqual(formatMemoryParts(2048), { value: '2.0', unit: 'KB' });
    assert.deepEqual(formatMemoryParts(0), { value: '0.0', unit: 'MB' });

    assert.deepEqual(formatLatencyMs(null), { value: '—', unit: '' });
    assert.deepEqual(formatLatencyMs(4.26), { value: '4.3', unit: 'ms' });
    assert.deepEqual(formatLatencyMs(43.2), { value: '43', unit: 'ms' });
    assert.deepEqual(formatLatencyMs(1234), { value: '1.23', unit: 's' });
  });
});
