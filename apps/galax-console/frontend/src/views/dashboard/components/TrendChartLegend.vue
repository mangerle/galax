<template>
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
        'is-hidden': hiddenKeys.has(s.key),
        'is-active': hasActiveHover || hoveredSeriesKey === s.key,
      }"
      :aria-pressed="!hiddenKeys.has(s.key)"
      :title="hiddenKeys.has(s.key) ? `显示 ${s.label}` : `隐藏 ${s.label}`"
      @click="emit('toggle', s.key)"
      @mouseenter="emit('hover-series', hiddenKeys.has(s.key) ? null : s.key)"
      @mouseleave="emit('hover-series', null)"
    >
      <span
        class="legend-dot"
        :style="{ backgroundColor: s.color, opacity: hiddenKeys.has(s.key) ? 0.35 : 1 }"
      ></span>
      <span class="legend-label">{{ s.label }}</span>
      <span v-if="displayPoint && !hiddenKeys.has(s.key)" class="legend-value">
        {{ formatValue(displayPoint[s.key], s) }}
      </span>
    </button>
  </div>
</template>

<script setup lang="ts">
import type { TrendPoint } from '../../../utils/trendChart';
import type { ChartSeriesDef } from './TrendChartCard.vue';

defineProps<{
  series: ChartSeriesDef[];
  hiddenKeys: ReadonlySet<string>;
  hoveredSeriesKey: string | null;
  hasActiveHover: boolean;
  /** 优先展示当前联动/悬停时刻的数据点，未悬停时回退为最新点 */
  displayPoint: TrendPoint | null;
  formatValue: (val: number | string | undefined, series: ChartSeriesDef) => string;
}>();

const emit = defineEmits<{
  (e: 'toggle', key: string): void;
  (e: 'hover-series', key: string | null): void;
}>();
</script>

<style scoped>
.trend-legend {
  display: flex;
  flex-wrap: wrap;
  gap: var(--space-1) var(--space-2);
  font-size: var(--font-size-xs);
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
</style>
