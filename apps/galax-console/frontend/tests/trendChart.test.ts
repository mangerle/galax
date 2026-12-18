import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import {
  CHART_VIEW_HEIGHT,
  CHART_VIEW_WIDTH,
  buildTrendPaths,
  getPointY,
  getTimeX,
  getWindowRange,
  getXPercent,
  getYPercent,
  resolveNearestPointIndex,
  type TrendPoint,
} from '../src/utils/trendChart.ts';

describe('trendChart 时间窗趋势图几何计算测试', () => {
  it('按锚点与窗口时长生成时间范围并安全回退非法入参', () => {
    assert.deepEqual(getWindowRange(100000, 60000), { startMs: 40000, endMs: 100000 });
    const fallback = getWindowRange(100000, 0);
    assert.equal(fallback.endMs - fallback.startMs, 1);
    assert.equal(getWindowRange(Number.NaN, 60000).endMs, 0);
  });

  it('按真实时间戳映射横坐标并钳制在绘图区范围内', () => {
    const range = getWindowRange(100000, 60000);
    assert.equal(getTimeX(40000, range), 10);
    assert.equal(getTimeX(70000, range), 500);
    assert.equal(getTimeX(100000, range), CHART_VIEW_WIDTH - 10);
    assert.equal(getTimeX(30000, range), 10, '早于窗口起点时钳制在左边界');
    assert.equal(getTimeX(120000, range), CHART_VIEW_WIDTH - 10, '晚于窗口终点时钳制在右边界');
    assert.equal(getXPercent(70000, range), 50);
  });

  it('纵坐标映射保持在绘图区范围内', () => {
    assert.equal(getPointY(0, 10), CHART_VIEW_HEIGHT - 10);
    assert.equal(getPointY(10, 10), 10);
    assert.equal(getPointY(20, 10), 10, '超出最大值时钳制在顶部');
    assert.equal(getPointY(5, 0), 10, '非正最大值回退安全值并使取值钳制顶部');
    assert.equal(getPointY(0, 0), 170);
    assert.equal(getYPercent(0, 10), ((CHART_VIEW_HEIGHT - 10) / CHART_VIEW_HEIGHT) * 100);
  });

  it('按时间戳构建折线与面积路径并在不足两点时返回空路径', () => {
    const range = getWindowRange(100000, 60000);
    const twoPoints: TrendPoint[] = [
      { timestamp: 40000, qps: 0 },
      { timestamp: 70000, qps: 10 },
    ];
    const twoPaths = buildTrendPaths(twoPoints, [{ key: 'qps' }], 10, range);
    assert.equal(twoPaths.qps.line, 'M 10 170 L 500 10');
    assert.equal(twoPaths.qps.area, 'M 10 170 L 500 10 L 500 170 L 10 170 Z');
    assert.deepEqual(buildTrendPaths(twoPoints.slice(0, 1), [{ key: 'qps' }], 10, range), {
      qps: { line: '', area: '' },
    });
    assert.deepEqual(
      buildTrendPaths([{ timestamp: 0, qps: 1 }, { timestamp: 0, qps: 2 }], [{ key: 'qps' }], 10, range),
      { qps: { line: '', area: '' } }
    );
  });

  it('三点及以上数据生成平滑贝塞尔曲线并闭合面积路径', () => {
    const range = getWindowRange(100000, 60000);
    const points: TrendPoint[] = [
      { timestamp: 40000, qps: 0 },
      { timestamp: 70000, qps: 10 },
      { timestamp: 100000, qps: 4 },
    ];
    const paths = buildTrendPaths(points, [{ key: 'qps' }], 10, range);
    assert.match(paths.qps.line, /^M 10 170 C /);
    assert.equal((paths.qps.line.match(/ C /g) || []).length, 2);
    assert.match(paths.qps.area, /L 990 170 L 10 170 Z$/);
  });

  it('指针位置按时间轴解析最近的采样点索引', () => {
    const range = getWindowRange(100000, 60000);
    const points: TrendPoint[] = [
      { timestamp: 40000, qps: 1 },
      { timestamp: 70000, qps: 2 },
      { timestamp: 100000, qps: 3 },
    ];
    assert.equal(resolveNearestPointIndex(0, 0, 1000, points, range), 0);
    assert.equal(resolveNearestPointIndex(500, 0, 1000, points, range), 1);
    assert.equal(resolveNearestPointIndex(1000, 0, 1000, points, range), 2);
    assert.equal(resolveNearestPointIndex(500, 0, 0, points, range), null);
    assert.equal(resolveNearestPointIndex(500, 0, 1000, [], range), null);
  });
});
