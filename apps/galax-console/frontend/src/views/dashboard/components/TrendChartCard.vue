<template>
  <a-card :title="title" :bordered="false" class="trend-card">
    <template #extra>
      <div
        v-if="series.length > 0"
        class="trend-legend"
        role="group"
        aria-label="指标图例，点击可隐藏或显示对应曲线"
      >
        <button
          v-for="s in series"
          :key="s.key"
          type="button"
          class="legend-item"
          :class="{
            'is-hidden': hiddenSet.has(s.key),
            'is-active': hoveredIndex !== null || hoveredSeriesKey === s.key,
          }"
          :aria-pressed="!hiddenSet.has(s.key)"
          :title="hiddenSet.has(s.key) ? `显示 ${s.label}` : `隐藏 ${s.label}`"
          @click="toggleSeries(s.key)"
          @mouseenter="handleLegendEnter(s.key)"
          @mouseleave="hoveredSeriesKey = null"
        >
          <span
            class="legend-dot"
            :style="{ backgroundColor: s.color, opacity: hiddenSet.has(s.key) ? 0.35 : 1 }"
          ></span>
          <span class="legend-label">{{ s.label }}</span>
          <span v-if="latestPoint && !hiddenSet.has(s.key)" class="legend-value">
            {{ formatPointVal(latestPoint[s.key], s) }}
          </span>
        </button>
      </div>
    </template>

    <div class="trend-container">
      <div v-if="showPlot" class="chart-shell">
        <div class="chart-grid">
          <div class="chart-axis" aria-hidden="true">
            <div class="axis-track">
              <span
                v-for="tick in axisTicks"
                :key="tick.position"
                class="axis-tick"
                :class="{ 'is-top': tick.isTop }"
                :style="{ top: `${tick.position}%` }"
              >
                {{ tick.label }}
              </span>
            </div>
          </div>

          <div
            ref="plotMainRef"
            class="plot-main"
            tabindex="0"
            role="group"
            :aria-label="`${title}，共 ${points.length} 个采样点，可使用左右方向键查看数据`"
            @pointermove="handlePointerMove"
            @pointerleave="handlePointerLeave"
            @touchstart.passive="handleTouch"
            @touchmove.passive="handleTouch"
            @keydown="handleKeydown"
            @focus="handleFocus"
            @blur="handleBlur"
          >
            <div v-if="hoveredPoint" class="chart-tooltip" :style="getTooltipStyle(hoveredPoint)">
              <div class="tooltip-time">{{ hoveredPoint.time }}</div>
              <div
                v-for="s in visibleSeries"
                :key="s.key"
                class="tooltip-row"
                :style="{ color: s.color }"
              >
                <span>{{ s.tooltipLabel || s.label }}:</span>
                <strong>{{ formatPointVal(hoveredPoint[s.key], s) }}</strong>
              </div>
            </div>

            <svg
              :viewBox="`0 0 ${CHART_VIEW_WIDTH} ${CHART_VIEW_HEIGHT}`"
              class="trend-svg"
              preserveAspectRatio="none"
              role="img"
              :aria-label="`${title}趋势图`"
            >
              <defs>
                <linearGradient
                  v-for="s in visibleSeries"
                  :id="`${idPrefix}-${s.key}`"
                  :key="s.key"
                  x1="0"
                  y1="0"
                  x2="0"
                  y2="1"
                >
                  <stop offset="0%" :style="{ stopColor: s.color }" stop-opacity="0.24" />
                  <stop offset="100%" :style="{ stopColor: s.color }" stop-opacity="0" />
                </linearGradient>
              </defs>

              <line
                v-for="y in GRID_LINE_YS"
                :key="y"
                x1="10"
                :y1="y"
                x2="990"
                :y2="y"
                class="grid-line"
              />
              <line x1="10" y1="170" x2="990" y2="170" class="baseline" />

              <template v-if="points.length >= 2">
                <g
                  v-for="s in visibleSeries"
                  :key="s.key"
                  class="series-group"
                  :class="{
                    'is-dimmed':
                      hoveredSeriesKey !== null &&
                      !hiddenSet.has(hoveredSeriesKey) &&
                      hoveredSeriesKey !== s.key,
                  }"
                >
                  <path :d="paths[s.key].area" :fill="`url(#${idPrefix}-${s.key})`" />
                  <path
                    :d="paths[s.key].line"
                    fill="none"
                    :style="{ stroke: s.color }"
                    stroke-width="2"
                    stroke-linecap="round"
                    stroke-linejoin="round"
                    vector-effect="non-scaling-stroke"
                  />
                </g>
              </template>

              <line
                v-if="hoveredPoint"
                :x1="getHoverX(hoveredPoint)"
                y1="10"
                :x2="getHoverX(hoveredPoint)"
                y2="170"
                class="crosshair"
              />
            </svg>

            <template v-if="hoveredPoint">
              <span
                v-for="s in visibleSeries"
                :key="s.key"
                class="hover-dot"
                :style="getHoverDotStyle(hoveredPoint, s)"
                aria-hidden="true"
              ></span>
            </template>
            <template v-else-if="points.length === 1">
              <span
                v-for="s in visibleSeries"
                :key="s.key"
                class="hover-dot single-dot"
                :style="getHoverDotStyle(points[0], s)"
                aria-hidden="true"
              ></span>
            </template>

            <span v-if="points.length === 1" class="collecting-badge">
              等待第 2 个采样点后连线
            </span>

            <div class="sr-only" aria-live="polite">{{ hoveredAriaText }}</div>
          </div>
        </div>

        <div class="chart-footer">
          <div class="footer-gutter" aria-hidden="true"></div>
          <div class="time-track" aria-hidden="true">
            <span>{{ timeLabels.start }}</span>
            <span>{{ timeLabels.mid }}</span>
            <span>{{ timeLabels.end }}</span>
          </div>
        </div>
      </div>

      <div v-else class="chart-placeholder" role="status" aria-live="polite">
        <div class="placeholder-bars" aria-hidden="true">
          <span v-for="index in 4" :key="index" class="placeholder-bar" :class="`bar-${index}`"></span>
        </div>
        <div class="placeholder-caption">
          <LineChartOutlined class="placeholder-icon" aria-hidden="true" />
          <div class="placeholder-text">
            <span class="placeholder-title">{{ placeholderTitle }}</span>
            <span class="placeholder-subtitle">{{ placeholderSubtitle }}</span>
          </div>
        </div>
      </div>
    </div>
  </a-card>
</template>

<script lang="ts" setup>
import { computed, ref, watch } from 'vue';
import { LineChartOutlined } from '@ant-design/icons-vue';
import { buildAxisTicks } from '../../../utils/chartAxis';
import { formatClockTime } from '../../../utils/dateFormat';
import {
  CHART_VIEW_HEIGHT,
  CHART_VIEW_WIDTH,
  buildTrendPaths,
  getTimeX,
  getWindowRange,
  getXPercent,
  getYPercent,
  resolveNearestPointIndex,
  type TrendPoint,
} from '../../../utils/trendChart';

export interface ChartSeriesDef {
  key: string;
  label: string;
  tooltipLabel?: string;
  color: string;
  unit?: string;
  decimals?: number;
}

const GRID_LINE_YS = [50, 90, 130];

const props = withDefaults(
  defineProps<{
    idPrefix: string;
    title: string;
    loadingTip?: string;
    emptyTitle?: string;
    emptySubtitle?: string;
    points: TrendPoint[];
    windowMs: number;
    series: ChartSeriesDef[];
    axisMinMax?: number;
    axisMax?: number;
    axisUnit?: string;
  }>(),
  {
    loadingTip: '正在收集监控指标...',
    emptyTitle: '',
    emptySubtitle: '等待首个采样点后开始绘制曲线',
    axisMinMax: 1,
    axisMax: 0,
    axisUnit: '',
  }
);

const plotMainRef = ref<HTMLElement | null>(null);
const hoveredIndex = ref<number | null>(null);
const hoveredSeriesKey = ref<string | null>(null);
const hiddenKeys = ref<string[]>([]);

const hiddenSet = computed(() => new Set(hiddenKeys.value));
const visibleSeries = computed(() =>
  props.series.filter((series) => !hiddenSet.value.has(series.key))
);
const hasPoints = computed(() => props.points.length >= 1);
const showPlot = computed(() => hasPoints.value && visibleSeries.value.length > 0);
const latestPoint = computed(() => props.points[props.points.length - 1]);
const hoveredPoint = computed(() =>
  hoveredIndex.value !== null ? props.points[hoveredIndex.value] ?? null : null
);
const allSeriesHidden = computed(
  () => props.series.length > 0 && visibleSeries.value.length === 0
);

// 固定时间窗以最新采样点为右锚点：暂停或手动刷新时窗口不会随系统时间继续滑动
const chartRange = computed(() => {
  const last = props.points[props.points.length - 1];
  const timestamp = Number(last?.timestamp ?? 0);
  return getWindowRange(Number.isFinite(timestamp) && timestamp > 0 ? timestamp : 0, props.windowMs);
});

const axisMaxValue = computed(() => {
  if (Number.isFinite(props.axisMax) && props.axisMax > 0) {
    return props.axisMax;
  }
  let max = Number.isFinite(props.axisMinMax) && props.axisMinMax > 0 ? props.axisMinMax : 1;
  for (const point of props.points) {
    for (const series of visibleSeries.value) {
      const value = Number(point[series.key] ?? 0);
      if (Number.isFinite(value) && value > max) {
        max = value;
      }
    }
  }
  return max;
});

const axisTicks = computed(() =>
  buildAxisTicks(axisMaxValue.value, props.axisUnit || visibleSeries.value[0]?.unit)
);

const paths = computed(() =>
  buildTrendPaths(props.points, visibleSeries.value, axisMaxValue.value, chartRange.value)
);

const timeLabels = computed(() => {
  const { startMs, endMs } = chartRange.value;
  return {
    start: formatClockTime(startMs),
    mid: formatClockTime(startMs + (endMs - startMs) / 2),
    end: formatClockTime(endMs),
  };
});

const placeholderTitle = computed(() => {
  if (props.series.length === 0) {
    return props.emptyTitle || '暂无可展示的指标';
  }
  if (!hasPoints.value) {
    return props.emptyTitle || props.loadingTip;
  }
  if (allSeriesHidden.value) {
    return '已隐藏全部指标';
  }
  return props.loadingTip;
});

const placeholderSubtitle = computed(() => {
  if (props.series.length === 0 || !hasPoints.value) {
    return props.emptySubtitle;
  }
  if (allSeriesHidden.value) {
    return '点击上方图例重新显示至少一条指标';
  }
  return props.emptySubtitle;
});

function handleLegendEnter(key: string): void {
  if (!hiddenSet.value.has(key)) {
    hoveredSeriesKey.value = key;
  }
}

function toggleSeries(key: string): void {
  if (hiddenKeys.value.includes(key)) {
    hiddenKeys.value = hiddenKeys.value.filter((item) => item !== key);
  } else {
    hiddenKeys.value = [...hiddenKeys.value, key];
  }
}

const getHoverX = (point: TrendPoint): number =>
  getTimeX(Number(point.timestamp), chartRange.value);

/** 动态计算 Tooltip 水平定位与锚点，避免首尾数据点使用居中偏移时溢出卡片边界被裁剪。 */
const getTooltipStyle = (point: TrendPoint): Record<string, string> => {
  const percent = getXPercent(Number(point.timestamp), chartRange.value);
  if (percent <= 18) {
    return { left: `${percent}%`, transform: 'translateX(0%)' };
  }
  if (percent >= 82) {
    return { left: `${percent}%`, transform: 'translateX(-100%)' };
  }
  return { left: `${percent}%`, transform: 'translateX(-50%)' };
};

const getHoverDotStyle = (point: TrendPoint, series: ChartSeriesDef): Record<string, string> => {
  const value = Number(point[series.key] ?? 0);
  return {
    left: `${getXPercent(Number(point.timestamp), chartRange.value)}%`,
    top: `${getYPercent(value, axisMaxValue.value)}%`,
    backgroundColor: series.color,
  };
};

const formatPointVal = (val: number | string | undefined, s: ChartSeriesDef): string => {
  const num = Number(val ?? 0);
  const safeNum = Number.isFinite(num) ? num : 0;
  const text = s.decimals !== undefined ? safeNum.toFixed(s.decimals) : String(safeNum);
  return s.unit ? `${text} ${s.unit}` : text;
};

const hoveredAriaText = computed(() => {
  const point = hoveredPoint.value;
  if (!point) return '';
  if (visibleSeries.value.length === 0) return '已隐藏全部指标';
  const parts = visibleSeries.value.map(
    (s) => `${s.tooltipLabel || s.label}: ${formatPointVal(point[s.key], s)}`
  );
  return `${point.time}，${parts.join('，')}`;
});

function updateHoverFromClientX(clientX: number): void {
  const element = plotMainRef.value;
  if (!element) return;
  const rect = element.getBoundingClientRect();
  hoveredIndex.value = resolveNearestPointIndex(
    clientX,
    rect.left,
    rect.width,
    props.points,
    chartRange.value
  );
}

function handlePointerMove(event: PointerEvent): void {
  if (event.pointerType === 'touch') {
    return;
  }
  updateHoverFromClientX(event.clientX);
}

function handlePointerLeave(): void {
  hoveredIndex.value = null;
}

function handleTouch(event: TouchEvent): void {
  const touch = event.touches[0];
  if (touch) {
    updateHoverFromClientX(touch.clientX);
  }
}

function handleFocus(): void {
  if (hoveredIndex.value === null && props.points.length > 0) {
    hoveredIndex.value = props.points.length - 1;
  }
}

function handleBlur(): void {
  hoveredIndex.value = null;
}

function handleKeydown(event: KeyboardEvent): void {
  const count = props.points.length;
  if (count === 0) return;
  let next =
    hoveredIndex.value === null ? null : Math.min(hoveredIndex.value, count - 1);
  switch (event.key) {
    case 'ArrowLeft':
      next = next === null ? count - 1 : Math.max(0, next - 1);
      break;
    case 'ArrowRight':
      next = next === null ? count - 1 : Math.min(count - 1, next + 1);
      break;
    case 'Home':
      next = 0;
      break;
    case 'End':
      next = count - 1;
      break;
    case 'Escape':
      next = null;
      break;
    default:
      return;
  }
  event.preventDefault();
  hoveredIndex.value = next;
}

watch(
  () => props.points.length,
  (count) => {
    if (hoveredIndex.value !== null && hoveredIndex.value >= count) {
      hoveredIndex.value = count > 0 ? count - 1 : null;
    }
  }
);
</script>

<style scoped>
.trend-card {
  height: 100%;
  background: var(--color-bg-elevated);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.trend-card :deep(.ant-card-head) {
  border-bottom-color: var(--color-border);
}

.trend-legend {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-1) var(--space-2);
  font-size: var(--font-size-sm);
  color: var(--color-text-secondary);
}

.legend-item {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 2px 6px;
  font: inherit;
  color: inherit;
  cursor: pointer;
  background: transparent;
  border: none;
  border-radius: var(--radius-sm);
  transition: background-color var(--transition-fast), color var(--transition-fast),
    opacity var(--transition-fast);
}

.legend-item:hover,
.legend-item.is-active {
  color: var(--color-text-heading);
  background: var(--color-bg-hover);
}

.legend-item:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 1px;
}

.legend-item.is-hidden {
  opacity: 0.45;
}

.legend-item.is-hidden .legend-label {
  text-decoration: line-through;
}

.legend-dot {
  display: inline-block;
  width: 8px;
  height: 8px;
  border-radius: 50%;
}

.legend-value {
  font-weight: 500;
  color: var(--color-text-secondary);
  font-variant-numeric: tabular-nums;
}

.legend-item.is-active .legend-value {
  font-weight: 600;
  color: var(--color-text-heading);
}

.trend-container {
  display: flex;
  align-items: stretch;
  justify-content: center;
  min-height: 200px;
}

.chart-shell {
  display: flex;
  flex-direction: column;
  width: 100%;
}

.chart-grid {
  display: grid;
  grid-template-columns: 56px minmax(0, 1fr);
  gap: var(--space-2);
  height: 200px;
}

.chart-axis {
  position: relative;
  min-width: 0;
}

.axis-track {
  position: absolute;
  top: 5.5556%;
  right: 0;
  bottom: 5.5556%;
  left: 0;
}

.axis-tick {
  position: absolute;
  right: 0;
  font-size: 11px;
  line-height: 12px;
  color: var(--color-text-muted);
  white-space: nowrap;
  font-variant-numeric: tabular-nums;
  opacity: 0.85;
  transform: translateY(-50%);
}

.axis-tick.is-top {
  font-weight: 500;
}

.plot-main {
  position: relative;
  min-width: 0;
  height: 100%;
  border-radius: var(--radius-sm);
  outline: none;
  touch-action: pan-y;
}

.plot-main:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 2px;
}

.trend-svg {
  display: block;
  width: 100%;
  height: 100%;
  overflow: visible;
}

.series-group {
  transition: opacity var(--transition-fast);
}

.series-group.is-dimmed {
  opacity: 0.22;
}

.grid-line {
  stroke: var(--color-border);
  stroke-width: 1;
}

.baseline {
  stroke: var(--color-border-strong);
  stroke-width: 1.5;
}

.crosshair {
  stroke: var(--color-border-strong);
  stroke-width: 1;
  stroke-dasharray: 3, 3;
}

.hover-dot {
  position: absolute;
  z-index: 5;
  width: 10px;
  height: 10px;
  border: 2px solid var(--color-bg-elevated);
  border-radius: 50%;
  box-shadow: var(--shadow-xs);
  pointer-events: none;
  transform: translate(-50%, -50%);
}

.hover-dot.single-dot {
  width: 11px;
  height: 11px;
  box-shadow: 0 0 0 4px var(--color-primary-soft);
}

.collecting-badge {
  position: absolute;
  top: var(--space-1);
  right: var(--space-1);
  z-index: 4;
  padding: 2px 8px;
  font-size: 11px;
  line-height: 16px;
  color: var(--color-text-tertiary);
  pointer-events: none;
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-pill);
}

.chart-tooltip {
  position: absolute;
  top: var(--space-2);
  z-index: 10;
  min-width: 140px;
  padding: var(--space-2) var(--space-3);
  font-size: var(--font-size-xs);
  pointer-events: none;
  background: var(--color-bg-elevated);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-md);
  box-shadow: var(--shadow-popover);
  transition: left var(--transition-fast), transform var(--transition-fast);
}

.tooltip-time {
  padding-bottom: var(--space-1);
  margin-bottom: var(--space-1);
  font-weight: 600;
  color: var(--color-text-secondary);
  border-bottom: 1px solid var(--color-border);
}

.tooltip-row {
  display: flex;
  justify-content: space-between;
  gap: var(--space-3);
  margin-top: 2px;
}

.chart-footer {
  display: grid;
  grid-template-columns: 56px minmax(0, 1fr);
  gap: var(--space-2);
  margin-top: var(--space-2);
  padding-top: var(--space-2);
  border-top: 1px solid var(--color-border);
}

.time-track {
  display: flex;
  justify-content: space-between;
  margin: 0 1%;
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
  font-variant-numeric: tabular-nums;
}

.chart-placeholder {
  position: relative;
  display: flex;
  align-items: center;
  justify-content: center;
  width: 100%;
  height: 200px;
  overflow: hidden;
  background: var(--color-bg-subtle);
  border: 1px dashed var(--color-border);
  border-radius: var(--radius-md);
}

.placeholder-bars {
  position: absolute;
  inset: 20px 24px;
  display: flex;
  flex-direction: column;
  justify-content: space-between;
  opacity: 0.6;
}

.placeholder-bar {
  height: 1px;
  background: var(--color-border-strong);
  border-radius: 1px;
}

.placeholder-bar.bar-1 {
  width: 100%;
}

.placeholder-bar.bar-2 {
  width: 86%;
}

.placeholder-bar.bar-3 {
  width: 70%;
}

.placeholder-bar.bar-4 {
  width: 54%;
}

.placeholder-caption {
  position: relative;
  z-index: 1;
  display: flex;
  align-items: center;
  gap: var(--space-2);
  padding: var(--space-2) var(--space-3);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-md);
  box-shadow: var(--shadow-xs);
}

.placeholder-icon {
  flex: none;
  font-size: 16px;
  color: var(--color-primary);
}

.placeholder-text {
  display: flex;
  flex-direction: column;
  gap: 1px;
}

.placeholder-title {
  font-size: var(--font-size-xs);
  font-weight: 500;
  line-height: 16px;
  color: var(--color-text-secondary);
}

.placeholder-subtitle {
  font-size: 11px;
  line-height: 15px;
  color: var(--color-text-muted);
}

@media (max-width: 768px) {
  .chart-grid,
  .chart-footer {
    grid-template-columns: 44px minmax(0, 1fr);
  }

  .axis-tick {
    font-size: 10px;
  }
}
</style>
