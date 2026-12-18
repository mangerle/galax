import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { formatDateTimeMs, formatDateTimeSeconds } from '../src/utils/dateFormat.ts';

describe('dateFormat 时间格式化纯函数测试', () => {
  it('毫秒与秒时间戳统一输出 YYYY-MM-DD HH:mm:ss', () => {
    const timestampMs = new Date(2026, 0, 2, 3, 4, 5).getTime();
    assert.equal(formatDateTimeMs(timestampMs), '2026-01-02 03:04:05');
    assert.equal(formatDateTimeSeconds(Math.floor(timestampMs / 1000)), '2026-01-02 03:04:05');
  });

  it('空值、零值与非法值返回占位符', () => {
    assert.equal(formatDateTimeMs(null), '-');
    assert.equal(formatDateTimeMs(undefined), '-');
    assert.equal(formatDateTimeMs(0), '-');
    assert.equal(formatDateTimeMs(Number.NaN), '-');
    assert.equal(formatDateTimeSeconds(-1), '-');
  });
});
