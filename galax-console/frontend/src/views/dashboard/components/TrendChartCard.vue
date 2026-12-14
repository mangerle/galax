<template>
  <a-card :title="title" :bordered="false" class="trend-card" style="position: relative;">
    <template #extra>
      <div class="trend-legend">
        <span v-for="s in series" :key="s.key" class="legend-item">
          <span class="legend-dot" :style="{ backgroundColor: s.color }"></span>{{ s.label }}
        </span>
      </div>
    </template>

    <div class="trend-container">
      <div v-if="points.length < 2" class="chart-loading">
        <a-spin :tip="loadingTip" />
      </div>

      <template v-else>
        <div
          v-if="hoveredIndex !== null && points[hoveredIndex]"
          class="chart-tooltip"
          :style="getTooltipStyle(hoveredIndex)"
        >
          <div class="tooltip-time">{{ points[hoveredIndex].time }}</div>
          <div
            v-for="s in series"
            :key="s.key"
            class="tooltip-row"
            :style="{ color: s.color }"
          >
            <span>{{ s.tooltipLabel || s.label }}:</span>
            <strong>{{ formatPointVal(points[hoveredIndex][s.key], s) }}</strong>
          </div>
        </div>

        <svg viewBox="0 0 1000 180" class="trend-svg" preserveAspectRatio="none">
          <defs>
            <linearGradient
              v-for="s in series"
              :id="`${idPrefix}-${s.key}`"
              :key="s.key"
              x1="0"
              y1="0"
              x2="0"
              y2="1"
            >
              <stop offset="0%" :stop-color="s.color" stop-opacity="0.35" />
              <stop offset="100%" :stop-color="s.color" stop-opacity="0.00" />
            </linearGradient>
          </defs>

          <line x1="10" y1="10" x2="990" y2="10" stroke="#f0f0f0" stroke-width="1" />
          <line x1="10" y1="50" x2="990" y2="50" stroke="#f0f0f0" stroke-width="1" />
          <line x1="10" y1="90" x2="990" y2="90" stroke="#f0f0f0" stroke-width="1" />
          <line x1="10" y1="130" x2="990" y2="130" stroke="#f0f0f0" stroke-width="1" />
          <line x1="10" y1="170" x2="990" y2="170" stroke="#f5f5f5" stroke-width="1.5" />

          <template v-for="s in series" :key="s.key">
            <path :d="paths[s.key].area" :fill="`url(#${idPrefix}-${s.key})`" />
            <path
              :d="paths[s.key].line"
              fill="none"
              :stroke="s.color"
              stroke-width="2.5"
              stroke-linecap="round"
              stroke-linejoin="round"
            />
          </template>

          <line
            v-if="hoveredIndex !== null && points[hoveredIndex]"
            :x1="getX(hoveredIndex)"
            y1="10"
            :x2="getX(hoveredIndex)"
            y2="170"
            stroke="#d9d9d9"
            stroke-dasharray="3,3"
            stroke-width="1"
          />

          <g v-if="hoveredIndex !== null && points[hoveredIndex]">
            <circle
              v-for="s in series"
              :key="s.key"
              :cx="getX(hoveredIndex)"
              :cy="getY(hoveredIndex, s.key)"
              r="5"
              :fill="s.color"
              stroke="#ffffff"
              stroke-width="2"
            />
          </g>

          <rect
            v-for="(_, idx) in points"
            :key="idx"
            :x="getX(idx) - hitRectWidth / 2"
            y="0"
            :width="hitRectWidth"
            height="180"
            fill="transparent"
            style="cursor: pointer"
            @mouseenter="hoveredIndex = idx"
            @mouseleave="hoveredIndex = null"
          />
        </svg>
      </template>
    </div>

    <div class="chart-footer">
      <div v-if="points.length >= 2" class="time-labels">
        <span>{{ points[0].time }}</span>
        <span>{{ points[Math.floor(points.length / 2)].time }}</span>
        <span>{{ points[points.length - 1].time }}</span>
      </div>
    </div>
  </a-card>
</template>

<script lang="ts" setup>
import { computed, ref } from 'vue';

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

const props = withDefaults(
  defineProps<{
    idPrefix: string;
    title: string;
    loadingTip?: string;
    points: Array<Record<string, number | string>>;
    maxPoints: number;
    series: ChartSeriesDef[];
  }>(),
  {
    loadingTip: '正在收集监控指标...',
  }
);

const hoveredIndex = ref<number | null>(null);

// 防御 maxPoints <= 1 导致的除零异常
const maxIntervalCount = computed(() => Math.max(1, props.maxPoints - 1));
const hitRectWidth = computed(() => 1000 / maxIntervalCount.value);

const getX = (index: number): number => {
  const width = 1000;
  const padding = 10;
  return padding + (index * (width - padding * 2)) / maxIntervalCount.value;
};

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

const maxVals = computed<Record<string, number>>(() => {
  const result: Record<string, number> = {};
  for (const s of props.series) {
    if (props.points.length === 0) {
      result[s.key] = s.minMax;
    } else {
      const vals = props.points.map((d) => Number(d[s.key] ?? 0));
      const rawMax = Math.max(s.minMax, ...vals);
      result[s.key] = s.maxScale ? rawMax * s.maxScale : rawMax;
    }
  }
  return result;
});

const getY = (index: number, key: string): number => {
  const point = props.points[index];
  if (!point) return 0;
  const height = 180;
  const padding = 10;
  const val = Number(point[key] ?? 0);
  const maxVal = maxVals.value[key] || 1;
  return height - padding - (val / maxVal) * (height - padding * 2);
};

const paths = computed<Record<string, { line: string; area: string }>>(() => {
  const result: Record<string, { line: string; area: string }> = {};
  const height = 180;
  const padding = 10;
  for (const s of props.series) {
    if (props.points.length < 2) {
      result[s.key] = { line: '', area: '' };
      continue;
    }
    const pts = props.points.map((_, index) => ({ x: getX(index), y: getY(index, s.key) }));
    let linePath = `M ${pts[0].x} ${pts[0].y}`;
    for (let i = 1; i < pts.length; i++) {
      linePath += ` L ${pts[i].x} ${pts[i].y}`;
    }
    const lastIdx = pts.length - 1;
    const areaPath = `${linePath} L ${pts[lastIdx].x} ${height - padding} L ${pts[0].x} ${height - padding} Z`;
    result[s.key] = { line: linePath, area: areaPath };
  }
  return result;
});

const formatPointVal = (val: number | string | undefined, s: ChartSeriesDef): string => {
  const num = Number(val ?? 0);
  const text = s.decimals !== undefined ? num.toFixed(s.decimals) : String(num);
  return s.unit ? `${text} ${s.unit}` : text;
};
</script>

<style scoped>
.trend-card {
  border-radius: 12px;
  box-shadow: 0 4px 10px rgba(0, 0, 0, 0.03);
}

.trend-legend {
  display: flex;
  gap: 16px;
  font-size: 13px;
  color: #595959;
}

.legend-item {
  display: flex;
  align-items: center;
  gap: 6px;
}

.legend-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  display: inline-block;
}

.trend-container {
  height: 180px;
  position: relative;
  display: flex;
  align-items: center;
  justify-content: center;
}

.chart-loading {
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  height: 100%;
}

.trend-svg {
  width: 100%;
  height: 100%;
  overflow: visible;
}

.chart-tooltip {
  position: absolute;
  top: 8px;
  background: rgba(255, 255, 255, 0.96);
  border: 1px solid #f0f0f0;
  border-radius: 8px;
  padding: 8px 12px;
  box-shadow: 0 4px 12px rgba(0, 0, 0, 0.12);
  pointer-events: none;
  z-index: 10;
  min-width: 140px;
  font-size: 12px;
  transition: left 0.12s ease, transform 0.12s ease;
}

.tooltip-time {
  font-weight: 600;
  color: #595959;
  margin-bottom: 4px;
  border-bottom: 1px solid #f0f0f0;
  padding-bottom: 4px;
}

.tooltip-row {
  display: flex;
  justify-content: space-between;
  gap: 10px;
  margin-top: 2px;
}

.chart-footer {
  margin-top: 8px;
  border-top: 1px solid #f5f5f5;
  padding-top: 8px;
}

.time-labels {
  display: flex;
  justify-content: space-between;
  font-size: 12px;
  color: #bfbfbf;
}
</style>
