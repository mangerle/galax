/** 趋势图几何计算纯函数：坐标映射、折线/面积路径与指针索引解析。 */

export const CHART_VIEW_WIDTH = 1000;
export const CHART_VIEW_HEIGHT = 180;
export const CHART_PADDING = 10;

/** 趋势图采样点数据。 */
export type TrendPoint = Record<string, number | string>;

/** 趋势图序列几何配置子集。 */
export interface TrendSeriesShape {
  key: string;
  minMax: number;
  maxScale?: number;
}

export interface TrendSeriesPaths {
  line: string;
  area: string;
}

/** 计算绘图区横轴区间数（防御 maxPoints <= 1 导致除零）。 */
export function getIntervalCount(maxPoints: number): number {
  return Math.max(1, maxPoints - 1);
}

/** 将采样点索引映射到 SVG 横坐标。 */
export function getPointX(index: number, maxPoints: number): number {
  const intervalCount = getIntervalCount(maxPoints);
  return CHART_PADDING + (index * (CHART_VIEW_WIDTH - CHART_PADDING * 2)) / intervalCount;
}

/** 将指标数值映射到 SVG 纵坐标（非法/非正最大值回退安全值）。 */
export function getPointY(value: number, maxValue: number): number {
  const safeValue = Number.isFinite(value) ? value : 0;
  const safeMax = Number.isFinite(maxValue) && maxValue > 0 ? maxValue : 1;
  const normalized = Math.min(1, Math.max(0, safeValue / safeMax));
  return (
    CHART_VIEW_HEIGHT - CHART_PADDING - normalized * (CHART_VIEW_HEIGHT - CHART_PADDING * 2)
  );
}

/** 计算每个序列的绘图区最大值（保留最小刻度与放大系数）。 */
export function computeMaxValues(
  points: TrendPoint[],
  series: TrendSeriesShape[]
): Record<string, number> {
  const result: Record<string, number> = {};
  for (const item of series) {
    let rawMax = item.minMax;
    for (const point of points) {
      const value = Number(point[item.key] ?? 0);
      if (Number.isFinite(value) && value > rawMax) {
        rawMax = value;
      }
    }
    result[item.key] = item.maxScale ? rawMax * item.maxScale : rawMax;
  }
  return result;
}

function roundCoordinate(value: number): number {
  return Number(value.toFixed(2));
}

function clampChartY(value: number): number {
  return Math.min(CHART_VIEW_HEIGHT - CHART_PADDING, Math.max(CHART_PADDING, value));
}

/**
 * 生成平滑折线路径：两点数据保持直线，三点及以上使用 Catmull-Rom 转三次贝塞尔曲线，
 * 并钳制控制点纵坐标在绘图区内，避免曲线过冲超出坐标网格。
 */
export function buildSmoothLinePath(points: Array<{ x: number; y: number }>): string {
  if (points.length === 0) {
    return '';
  }
  let path = `M ${roundCoordinate(points[0].x)} ${roundCoordinate(points[0].y)}`;
  if (points.length === 2) {
    return `${path} L ${roundCoordinate(points[1].x)} ${roundCoordinate(points[1].y)}`;
  }
  for (let index = 0; index < points.length - 1; index += 1) {
    const previous = index > 0 ? points[index - 1] : points[index];
    const current = points[index];
    const next = points[index + 1];
    const nextNext = index + 2 < points.length ? points[index + 2] : points[index + 1];
    const cp1x = roundCoordinate(current.x + (next.x - previous.x) / 6);
    const cp1y = roundCoordinate(clampChartY(current.y + (next.y - previous.y) / 6));
    const cp2x = roundCoordinate(next.x - (nextNext.x - current.x) / 6);
    const cp2y = roundCoordinate(clampChartY(next.y - (nextNext.y - current.y) / 6));
    path += ` C ${cp1x} ${cp1y}, ${cp2x} ${cp2y}, ${roundCoordinate(next.x)} ${roundCoordinate(next.y)}`;
  }
  return path;
}

/** 构建所有序列的折线与面积路径。 */
export function buildTrendPaths(
  points: TrendPoint[],
  series: TrendSeriesShape[],
  maxValues: Record<string, number>,
  maxPoints: number
): Record<string, TrendSeriesPaths> {
  const result: Record<string, TrendSeriesPaths> = {};
  for (const item of series) {
    if (points.length < 2) {
      result[item.key] = { line: '', area: '' };
      continue;
    }
    const spaces = points.map((point, index) => ({
      x: getPointX(index, maxPoints),
      y: getPointY(Number(point[item.key] ?? 0), maxValues[item.key] ?? item.minMax),
    }));
    const linePath = buildSmoothLinePath(spaces);
    const lastIndex = spaces.length - 1;
    const baseline = CHART_VIEW_HEIGHT - CHART_PADDING;
    const areaPath = `${linePath} L ${spaces[lastIndex].x} ${baseline} L ${spaces[0].x} ${baseline} Z`;
    result[item.key] = { line: linePath, area: areaPath };
  }
  return result;
}

/**
 * 根据指针在绘图区内的水平位置解析最近采样点索引。
 *
 * 指针事件挂载在 HTML 容器而非拉伸后的 SVG 上，避免 preserveAspectRatio="none"
 * 造成的坐标换算与标记变形。
 */
export function resolveHoverIndex(
  clientX: number,
  rectLeft: number,
  rectWidth: number,
  maxPoints: number,
  pointCount: number
): number | null {
  if (pointCount <= 0 || rectWidth <= 0) {
    return null;
  }
  const ratio = Math.min(1, Math.max(0, (clientX - rectLeft) / rectWidth));
  const plotX = ratio * CHART_VIEW_WIDTH;
  const intervalCount = getIntervalCount(maxPoints);
  const usableWidth = CHART_VIEW_WIDTH - CHART_PADDING * 2;
  const rawIndex = Math.round(((plotX - CHART_PADDING) / usableWidth) * intervalCount);
  return Math.min(pointCount - 1, Math.max(0, rawIndex));
}

/** 将索引映射为容器百分比坐标，用于 HTML 悬停标记与提示框定位。 */
export function getXPercent(index: number, maxPoints: number): number {
  return (getPointX(index, maxPoints) / CHART_VIEW_WIDTH) * 100;
}

/** 将指标值映射为容器百分比纵坐标。 */
export function getYPercent(value: number, maxValue: number): number {
  return (getPointY(value, maxValue) / CHART_VIEW_HEIGHT) * 100;
}
