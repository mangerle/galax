import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  CHART_VIEW_HEIGHT,
  CHART_VIEW_WIDTH,
  buildTrendPaths,
  computeMaxValues,
  getIntervalCount,
  getPointX,
  getPointY,
  getXPercent,
  getYPercent,
  resolveHoverIndex,
  type TrendPoint,
} from '../src/utils/trendChart.ts';

const series = [
  { key: 'qps', minMax: 5 },
  { key: 'ws', minMax: 2, maxScale: 1.1 },
];

describe('trendChart 趋势图几何计算测试', () => {
  it('最大值计算保留最小刻度与放大系数并忽略非法值', () => {
    const points: TrendPoint[] = [
      { time: 'a', qps: 3, ws: 1 },
      { time: 'b', qps: 12, ws: 5 },
      { time: 'c', qps: Number.NaN, ws: '4' },
    ];
    const maxValues = computeMaxValues(points, series);
    assert.equal(maxValues.qps, 12);
    assert.equal(maxValues.ws, 5.5);
    assert.deepEqual(computeMaxValues([], series), { qps: 5, ws: 2.2 });
  });

  it('横纵坐标映射保持在绘图区范围内', () => {
    assert.equal(getIntervalCount(20), 19);
    assert.equal(getIntervalCount(1), 1);
    assert.equal(getPointX(0, 20), 10);
    assert.equal(getPointX(19, 20), CHART_VIEW_WIDTH - 10);
    assert.equal(getPointY(0, 10), CHART_VIEW_HEIGHT - 10);
    assert.equal(getPointY(10, 10), 10);
    assert.equal(getPointY(20, 10), 10, '超出最大值时钳制在顶部');
    assert.equal(getPointY(5, 0), 10, '非正最大值回退安全值并使取值钳制顶部');
    assert.equal(getPointY(0, 0), 170);
    assert.equal(getXPercent(0, 20), 1);
    assert.equal(getYPercent(0, 10), (CHART_VIEW_HEIGHT - 10) / CHART_VIEW_HEIGHT * 100);
  });

  it('构建折线与面积路径并在不足两点时返回空路径', () => {
    const points: TrendPoint[] = [
      { time: 'a', qps: 0 },
      { time: 'b', qps: 10 },
    ];
    const maxValues = computeMaxValues(points, [series[0]]);
    const paths = buildTrendPaths(points, [series[0]], maxValues, 2);
    assert.match(paths.qps.line, /^M 10 170 L 990 10$/);
    assert.match(paths.qps.area, /L 990 170 L 10 170 Z$/);
    assert.deepEqual(buildTrendPaths(points.slice(0, 1), [series[0]], maxValues, 2), {
      qps: { line: '', area: '' },
    });
  });

  it('三点及以上数据生成平滑贝塞尔曲线并闭合面积路径', () => {
    const points: TrendPoint[] = [
      { time: 'a', qps: 0 },
      { time: 'b', qps: 10 },
      { time: 'c', qps: 4 },
    ];
    const maxValues = computeMaxValues(points, [series[0]]);
    const paths = buildTrendPaths(points, [series[0]], maxValues, 3);
    assert.match(paths.qps.line, /^M 10 170 C /);
    assert.equal((paths.qps.line.match(/ C /g) || []).length, 2);
    assert.match(paths.qps.area, /L 990 170 L 10 170 Z$/);
  });

  it('指针位置与索引解析按下标区间正确取整并钳制边界', () => {
    assert.equal(resolveHoverIndex(0, 0, 1000, 20, 5), 0);
    assert.equal(resolveHoverIndex(1000, 0, 1000, 20, 5), 4);
    assert.equal(resolveHoverIndex(500, 0, 1000, 20, 20), 10);
    assert.equal(resolveHoverIndex(500, 0, 0, 20, 20), null);
    assert.equal(resolveHoverIndex(500, 0, 1000, 20, 0), null);
  });
});
