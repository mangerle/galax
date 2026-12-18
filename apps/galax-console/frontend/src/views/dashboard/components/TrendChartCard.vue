<template>
  <a-card :title="title" :bordered="false" class="trend-card">
    <template #extra>
      <div class="trend-legend" role="group" aria-label="指标图例，点击可隐藏或显示对应曲线">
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
      <div v-if="showPlot" class="plot-layout">
        <div v-if="leftAxis" class="chart-axis chart-axis-left" aria-hidden="true">
          <div class="axis-ticks">
            <span
              v-for="tick in leftAxis.ticks"
              :key="tick.position"
              class="axis-tick"
              :class="{ 'is-top': tick.isTop }"
              :style="{ top: `${tick.position}%`, color: tick.isTop ? leftAxis.color : undefined }"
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
          <div
            v-if="hoveredPoint"
            class="chart-tooltip"
            :style="getTooltipStyle(hoveredIndex as number)"
          >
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
                <stop offset="0%" :style="{ stopColor: s.color }" stop-opacity="0.28" />
                <stop offset="100%" :style="{ stopColor: s.color }" stop-opacity="0" />
              </linearGradient>
            </defs>

            <line
              v-for="ratio in [0.0556, 0.2778, 0.5, 0.7222]"
              :key="ratio"
              x1="10"
              :y1="ratio * CHART_VIEW_HEIGHT"
              x2="990"
              :y2="ratio * CHART_VIEW_HEIGHT"
              class="grid-line"
            />
            <line x1="10" y1="170" x2="990" y2="170" class="baseline" />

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

            <line
              v-if="hoveredIndex !== null && hoveredPoint"
              :x1="getPointX(hoveredIndex, maxPoints)"
              y1="10"
              :x2="getPointX(hoveredIndex, maxPoints)"
              y2="170"
              class="crosshair"
            />
          </svg>

          <!-- 使用 HTML 定位绘制悬停圆点，避免 SVG 非等比拉伸导致圆点变形 -->
          <template v-if="hoveredIndex !== null && hoveredPoint">
            <span
              v-for="s in visibleSeries"
              :key="s.key"
              class="hover-dot"
              :style="getHoverDotStyle(hoveredIndex, s)"
              aria-hidden="true"
            ></span>
          </template>

          <div class="sr-only" aria-live="polite">{{ hoveredAriaText }}</div>
        </div>

        <div v-if="rightAxis" class="chart-axis chart-axis-right" aria-hidden="true">
          <div class="axis-ticks">
            <span
              v-for="tick in rightAxis.ticks"
              :key="tick.position"
              class="axis-tick"
              :class="{ 'is-top': tick.isTop }"
              :style="{ top: `${tick.position}%`, color: tick.isTop ? rightAxis.color : undefined }"
            >
              {{ tick.label }}
            </span>
          </div>
        </div>
      </div>

      <div v-else class="chart-placeholder" role="status" aria-live="polite">
        <div class="placeholder-grid" aria-hidden="true"></div>
        <div class="placeholder-content">
          <div class="placeholder-icon" aria-hidden="true"><LineChartOutlined /></div>
          <div class="placeholder-title">{{ placeholderTitle }}</div>
          <div class="placeholder-subtitle">{{ placeholderSubtitle }}</div>
        </div>
      </div>
    </div>

    <div class="chart-footer">
      <div v-if="showPlot" class="time-labels">
        <span>{{ points[0].time }}</span>
        <span>{{ points[Math.floor(points.length / 2)].time }}</span>
        <span>{{ points[points.length - 1].time }}</span>
      </div>
    </div>
  </a-card>
</template>

<script lang="ts" setup>
import { computed, ref } from 'vue';
import { LineChartOutlined } from '@ant-design/icons-vue';
import { buildAxisTicks, type ChartAxisTick } from '../../../utils/chartAxis';
import {
  CHART_VIEW_HEIGHT,
  CHART_VIEW_WIDTH,
  buildTrendPaths,
  computeMaxValues,
  getIntervalCount,
  getPointX,
  getYPercent,
  resolveHoverIndex,
  type TrendPoint,
} from '../../../utils/trendChart';

export interface ChartSeriesDef {
  key: string;
  label: string;
  tooltipLabel?: string;
  color: string;
  minMax: number;
  maxScale?: number;
  unit?: string;
  decimals?: number;
}

interface ChartAxisConfig {
  key: string;
  color: string;
  ticks: ChartAxisTick[];
}

const props = withDefaults(
  defineProps<{
    idPrefix: string;
    title: string;
    loadingTip?: string;
    points: TrendPoint[];
    maxPoints: number;
    series: ChartSeriesDef[];
  }>(),
  {
    loadingTip: '正在收集监控指标...',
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
const maxIntervalCount = computed(() => getIntervalCount(props.maxPoints));
const hasChartData = computed(() => props.points.length >= 2);
const showPlot = computed(() => hasChartData.value && visibleSeries.value.length > 0);
const latestPoint = computed(() => props.points[props.points.length - 1]);
const hoveredPoint = computed(() =>
  hoveredIndex.value !== null ? props.points[hoveredIndex.value] ?? null : null
);

const allSeriesHidden = computed(
  () => props.series.length > 0 && visibleSeries.value.length === 0
);

const placeholderTitle = computed(() => {
  if (hasChartData.value && allSeriesHidden.value) {
    return '已隐藏全部指标';
  }
  return props.loadingTip;
});

const placeholderSubtitle = computed(() => {
  if (hasChartData.value && allSeriesHidden.value) {
    return '点击上方图例重新显示至少一条指标';
  }
  return `已采集 ${props.points.length} / 2 个采样点，达到 2 个点后开始绘制趋势`;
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

/**
 * 动态计算 Tooltip 水平定位与锚点，避免首尾数据点使用居中偏移时溢出卡片边界被裁剪。
 */
const getTooltipStyle = (index: number): Record<string, string> => {
  const paddingPercent = 1;
  const rawPercent =
    paddingPercent + (index * (100 - paddingPercent * 2)) / maxIntervalCount.value;
  const percent = Math.min(100, Math.max(0, rawPercent));

  if (percent <= 18) {
    return { left: `${percent}%`, transform: 'translateX(0%)' };
  }
  if (percent >= 82) {
    return { left: `${percent}%`, transform: 'translateX(-100%)' };
  }
  return { left: `${percent}%`, transform: 'translateX(-50%)' };
};

const maxVals = computed<Record<string, number>>(() =>
  computeMaxValues(props.points, visibleSeries.value)
);

const buildAxis = (series?: ChartSeriesDef): ChartAxisConfig | null => {
  if (!series) return null;
  const maxValue = maxVals.value[series.key] ?? series.minMax;
  return {
    key: series.key,
    color: series.color,
    ticks: buildAxisTicks(maxValue, series.unit),
  };
};

const leftAxis = computed(() => buildAxis(visibleSeries.value[0]));
const rightAxis = computed(() =>
  visibleSeries.value.length > 1 ? buildAxis(visibleSeries.value[1]) : null
);

const paths = computed(() =>
  buildTrendPaths(props.points, visibleSeries.value, maxVals.value, props.maxPoints)
);

const getHoverDotStyle = (index: number, series: ChartSeriesDef): Record<string, string> => {
  const point = props.points[index];
  const value = Number(point?.[series.key] ?? 0);
  const maxValue = maxVals.value[series.key] ?? series.minMax;
  return {
    left: `${(getPointX(index, props.maxPoints) / CHART_VIEW_WIDTH) * 100}%`,
    top: `${getYPercent(value, maxValue)}%`,
    backgroundColor: series.color,
  };
};

const formatPointVal = (val: number | string | undefined, s: ChartSeriesDef): string => {
  const num = Number(val ?? 0);
  const text = s.decimals !== undefined ? num.toFixed(s.decimals) : String(num);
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
  hoveredIndex.value = resolveHoverIndex(
    clientX,
    rect.left,
    rect.width,
    props.maxPoints,
    props.points.length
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
  let next = hoveredIndex.value;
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
</script>

<style scoped>
.trend-card {
  height: 100%;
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
  color: var(--color-text-muted);
  font-variant-numeric: tabular-nums;
}

.legend-item.is-active .legend-value {
  font-weight: 600;
  color: var(--color-text-heading);
}

.trend-container {
  position: relative;
  display: flex;
  align-items: stretch;
  justify-content: center;
  height: 180px;
}

.plot-layout {
  display: flex;
  align-items: stretch;
  gap: var(--space-2);
  width: 100%;
  height: 180px;
}

.chart-axis {
  position: relative;
  flex: none;
  width: 64px;
  height: 180px;
}

.axis-ticks {
  position: absolute;
  top: 10px;
  right: 0;
  bottom: 10px;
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
  transform: translateY(-50%);
}

.chart-axis-right .axis-tick {
  right: auto;
  left: 0;
}

.axis-tick.is-top {
  font-weight: 500;
}

.plot-main {
  position: relative;
  flex: 1;
  min-width: 0;
  height: 180px;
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
  border: 2px solid var(--color-bg-container);
  border-radius: 50%;
  box-shadow: var(--shadow-xs);
  pointer-events: none;
  transform: translate(-50%, -50%);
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

.chart-placeholder {
  position: relative;
  display: flex;
  align-items: center;
  justify-content: center;
  width: 100%;
  height: 180px;
  overflow: hidden;
  background: var(--color-bg-subtle);
  border: 1px dashed var(--color-border-strong);
  border-radius: var(--radius-md);
}

.placeholder-grid {
  position: absolute;
  inset: 0;
  background-image:
    linear-gradient(var(--color-border) 1px, transparent 1px),
    linear-gradient(90deg, var(--color-border) 1px, transparent 1px);
  background-size: 100% 45px, 12.5% 100%;
  opacity: 0.7;
}

.placeholder-content {
  position: relative;
  z-index: 1;
  display: flex;
  flex-direction: column;
  align-items: center;
  gap: var(--space-1);
  padding: var(--space-3) var(--space-4);
  text-align: center;
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-sm);
}

.placeholder-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  width: 32px;
  height: 32px;
  font-size: 18px;
  color: var(--color-primary);
  background: var(--color-primary-soft);
  border-radius: var(--radius-md);
}

.placeholder-title {
  font-size: var(--font-size-sm);
  font-weight: 500;
  color: var(--color-text-secondary);
}

.placeholder-subtitle {
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
}

.chart-footer {
  margin-top: var(--space-2);
  padding-top: var(--space-2);
  border-top: 1px solid var(--color-border);
}

.time-labels {
  display: flex;
  justify-content: space-between;
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
  font-variant-numeric: tabular-nums;
}

@media (max-width: 768px) {
  .chart-axis {
    width: 48px;
  }

  .axis-tick {
    font-size: 10px;
  }
}
</style>
