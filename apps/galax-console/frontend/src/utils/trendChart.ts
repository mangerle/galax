/** 时间窗趋势图几何计算纯函数：按真实时间戳映射横坐标、构建曲线并解析最近采样点。 */

export const CHART_VIEW_WIDTH = 1000;
export const CHART_VIEW_HEIGHT = 180;
export const CHART_PADDING = 10;

/** 趋势图采样点数据，需携带毫秒时间戳字段。 */
export type TrendPoint = Record<string, number | string>;

/** 趋势图序列几何配置子集。 */
export interface TrendSeriesShape {
  key: string;
}

export interface TrendSeriesPaths {
  line: string;
  area: string;
}

/** 时间窗横轴范围（毫秒）。 */
export interface TrendWindowRange {
  startMs: number;
  endMs: number;
}

/** 根据锚点时间与窗口时长计算横轴起止范围，非法入参回退安全值避免除零。 */
export function getWindowRange(anchorMs: number, windowMs: number): TrendWindowRange {
  const safeSpan = Number.isFinite(windowMs) && windowMs > 0 ? windowMs : 1;
  const safeAnchor = Number.isFinite(anchorMs) ? anchorMs : 0;
  return { startMs: safeAnchor - safeSpan, endMs: safeAnchor };
}

/** 将时间戳映射到 SVG 横坐标；窗口外时间戳钳制在绘图区左右边界。 */
export function getTimeX(timestampMs: number, range: TrendWindowRange): number {
  const span = range.endMs - range.startMs;
  if (!Number.isFinite(timestampMs) || !Number.isFinite(span) || span <= 0) {
    return CHART_VIEW_WIDTH - CHART_PADDING;
  }
  const ratio = Math.min(1, Math.max(0, (timestampMs - range.startMs) / span));
  return CHART_PADDING + ratio * (CHART_VIEW_WIDTH - CHART_PADDING * 2);
}

/** 将时间戳映射为绘图区容器百分比横坐标。 */
export function getXPercent(timestampMs: number, range: TrendWindowRange): number {
  return (getTimeX(timestampMs, range) / CHART_VIEW_WIDTH) * 100;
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

/** 将指标值映射为容器百分比纵坐标。 */
export function getYPercent(value: number, maxValue: number): number {
  return (getPointY(value, maxValue) / CHART_VIEW_HEIGHT) * 100;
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

/**
 * 构建与时间窗对应的折线与面积路径。
 *
 * 横坐标由采样点的毫秒时间戳与窗口范围决定，最新采样点固定在右端，
 * 窗口尚未积累满时左侧自然留白；非有限时间戳与不足两点的序列返回空路径。
 */
export function buildTrendPaths(
  points: TrendPoint[],
  series: TrendSeriesShape[],
  axisMax: number,
  range: TrendWindowRange,
  timestampKey = 'timestamp'
): Record<string, TrendSeriesPaths> {
  const result: Record<string, TrendSeriesPaths> = {};
  for (const item of series) {
    const coordinates: Array<{ x: number; y: number }> = [];
    for (const point of points) {
      const timestamp = Number(point[timestampKey]);
      const value = Number(point[item.key] ?? 0);
      if (!Number.isFinite(timestamp) || timestamp <= 0 || !Number.isFinite(value)) {
        continue;
      }
      coordinates.push({ x: getTimeX(timestamp, range), y: getPointY(value, axisMax) });
    }
    if (coordinates.length < 2) {
      result[item.key] = { line: '', area: '' };
      continue;
    }
    const linePath = buildSmoothLinePath(coordinates);
    const first = coordinates[0];
    const last = coordinates[coordinates.length - 1];
    const baseline = CHART_VIEW_HEIGHT - CHART_PADDING;
    const areaPath = `${linePath} L ${roundCoordinate(last.x)} ${baseline} L ${roundCoordinate(first.x)} ${baseline} Z`;
    result[item.key] = { line: linePath, area: areaPath };
  }
  return result;
}

/**
 * 根据指针水平位置解析时间窗内最近的采样点索引。
 *
 * 按真实时间轴换算目标时刻，而非按数组下标均分，保证采样稀疏或窗口未满时悬停准确。
 */
export function resolveNearestPointIndex(
  clientX: number,
  rectLeft: number,
  rectWidth: number,
  points: TrendPoint[],
  range: TrendWindowRange,
  timestampKey = 'timestamp'
): number | null {
  if (points.length === 0 || !Number.isFinite(rectWidth) || rectWidth <= 0) {
    return null;
  }
  if (!Number.isFinite(clientX) || !Number.isFinite(rectLeft)) {
    return null;
  }
  const ratio = Math.min(1, Math.max(0, (clientX - rectLeft) / rectWidth));
  const plotX = ratio * CHART_VIEW_WIDTH;
  const usableWidth = CHART_VIEW_WIDTH - CHART_PADDING * 2;
  const timeRatio = Math.min(1, Math.max(0, (plotX - CHART_PADDING) / usableWidth));
  const targetMs = range.startMs + timeRatio * (range.endMs - range.startMs);
  let bestIndex = -1;
  let bestDistance = Number.POSITIVE_INFINITY;
  points.forEach((point, index) => {
    const timestamp = Number(point[timestampKey]);
    if (!Number.isFinite(timestamp)) {
      return;
    }
    const distance = Math.abs(timestamp - targetMs);
    if (distance < bestDistance) {
      bestDistance = distance;
      bestIndex = index;
    }
  });
  return bestIndex >= 0 ? bestIndex : null;
}
