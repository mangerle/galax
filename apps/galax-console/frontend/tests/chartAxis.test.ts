import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { buildAxisTicks, formatAxisValue } from '../src/utils/chartAxis.ts';

describe('chartAxis 坐标轴刻度纯函数测试', () => {
  it('生成从最大值到零的五等分刻度并为顶部刻度附加单位', () => {
    const ticks = buildAxisTicks(5, 'req/s');
    assert.equal(ticks.length, 5);
    assert.deepEqual(
      ticks.map((tick) => tick.position),
      [0, 25, 50, 75, 100]
    );
    assert.equal(ticks[0].label, '5 req/s');
    assert.equal(ticks[0].isTop, true);
    assert.equal(ticks[1].label, '3.8');
    assert.equal(ticks[4].value, 0);
    assert.equal(ticks[4].label, '0');
  });

  it('最大值非法时回退安全刻度且数值格式化保持紧凑', () => {
    assert.equal(formatAxisValue(110), '110');
    assert.equal(formatAxisValue(10), '10');
    assert.equal(formatAxisValue(12.34), '12.3');
    assert.equal(formatAxisValue(2.5), '2.5');

    const ticks = buildAxisTicks(Number.NaN, '%');
    assert.equal(ticks[0].label, '1 %');
    assert.equal(ticks[4].value, 0);
  });
});
