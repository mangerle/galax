<template>
  <div class="stat-card" :class="`status-${status}`">
    <div class="stat-head">
      <a-tooltip v-if="tooltip" :title="tooltip">
        <span class="stat-label is-tooltip">{{ label }}</span>
      </a-tooltip>
      <span v-else class="stat-label">{{ label }}</span>
      <span
        v-if="status !== 'normal'"
        class="stat-status"
        :aria-label="status === 'danger' ? '告警' : '提醒'"
      >
        {{ status === 'danger' ? '告警' : '提醒' }}
      </span>
    </div>

    <div class="stat-body" :class="{ 'is-side': secondarySide }">
      <div class="stat-value">
        <span class="stat-number">{{ value }}</span>
        <span v-if="unit" class="stat-unit">{{ unit }}</span>
      </div>

      <div
        v-if="secondarySide && secondary.length > 0"
        class="stat-details"
      >
        <div
          v-for="item in secondary"
          :key="item.label"
          class="detail-item"
          :class="{ 'is-alert': item.alert }"
        >
          <span class="detail-label">{{ item.label }}</span>
          <span class="detail-value">{{ item.value }}</span>
        </div>
      </div>
    </div>

    <div v-if="!secondarySide && secondary.length > 0" class="stat-secondary">
      <span
        v-for="item in secondary"
        :key="item.label"
        class="secondary-item"
        :class="{ 'is-alert': item.alert }"
      >
        <span class="secondary-label">{{ item.label }}</span>
        <span class="secondary-value">{{ item.value }}</span>
      </span>
    </div>

    <MiniSparkline
      v-if="sparklineValues.length > 0"
      class="stat-sparkline"
      :values="sparklineValues"
      :color="resolvedSparklineColor"
      :label="sparklineLabel || label"
    />
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import MiniSparkline from './MiniSparkline.vue';

/** 指标卡状态：用于阈值高亮与状态标记。 */
export type StatStatus = 'normal' | 'warning' | 'danger';

/** 指标卡次级信息项。 */
export interface StatSecondaryItem {
  label: string;
  value: string;
  alert?: boolean;
}

const props = withDefaults(
  defineProps<{
    label: string;
    value: string | number;
    unit?: string;
    tooltip?: string;
    status?: StatStatus;
    secondary?: StatSecondaryItem[];
    /** 次级信息显示在主数值右侧并放大字号，用于充分利用横向空白 */
    secondarySide?: boolean;
    sparklineValues?: number[];
    sparklineColor?: string;
    sparklineLabel?: string;
  }>(),
  {
    unit: '',
    tooltip: '',
    status: 'normal',
    secondary: () => [],
    secondarySide: false,
    sparklineValues: () => [],
    sparklineColor: 'var(--color-primary)',
    sparklineLabel: '',
  }
);

/** 告警或提醒态下迷你折线同步采用对应语义色，避免红字告警配橙色/蓝色折线的语义分裂。 */
const resolvedSparklineColor = computed(() => {
  if (props.status === 'danger') return 'var(--color-danger)';
  if (props.status === 'warning') return 'var(--color-warning)';
  return props.sparklineColor;
});
</script>

<style scoped>
.stat-card {
  display: flex;
  flex-direction: column;
  gap: 2px;
  min-width: 0;
  height: 100%;
}

.stat-head {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  min-width: 0;
}

.stat-label {
  flex: 1 1 auto;
  width: fit-content;
  min-width: 0;
  overflow: hidden;
  font-size: var(--font-size-sm);
  color: var(--color-text-secondary);
  text-overflow: ellipsis;
  white-space: nowrap;
}

.stat-label.is-tooltip {
  cursor: help;
  border-bottom: 1px dashed var(--color-border-strong);
}

.stat-status {
  flex: none;
  padding: 0 6px;
  font-size: var(--font-size-xs);
  line-height: 18px;
  color: var(--color-text-secondary);
  background: var(--color-bg-muted);
  border-radius: var(--radius-pill);
}

.status-warning .stat-status {
  color: var(--color-warning-text);
  background: var(--color-warning-soft);
}

.status-danger .stat-status {
  color: var(--color-danger-text);
  background: var(--color-danger-soft);
}

.stat-body {
  display: flex;
  flex-direction: column;
  min-width: 0;
}

.stat-body.is-side {
  flex-direction: row;
  flex-wrap: wrap;
  align-items: flex-end;
  justify-content: space-between;
  gap: 4px var(--space-3);
}

.stat-value {
  display: flex;
  align-items: baseline;
  gap: 4px;
  margin-top: 2px;
  font-variant-numeric: tabular-nums;
}

.stat-number {
  font-size: 28px;
  font-weight: 600;
  line-height: 1.2;
  color: var(--color-text-heading);
}

.stat-unit {
  font-size: var(--font-size-base);
  color: var(--color-text-muted);
}

.status-warning .stat-number {
  color: var(--color-warning-text);
}

.status-danger .stat-number {
  color: var(--color-danger-text);
}

.stat-details {
  display: flex;
  flex-wrap: wrap;
  justify-content: flex-end;
  gap: 4px var(--space-4);
  margin-left: auto;
}

.detail-item {
  display: flex;
  flex-direction: column;
  gap: 1px;
  min-width: 0;
  text-align: right;
}

.detail-label {
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
  white-space: nowrap;
}

.detail-value {
  font-size: var(--font-size-base);
  font-weight: 500;
  line-height: 1.35;
  color: var(--color-text-secondary);
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.detail-item.is-alert .detail-value {
  font-weight: 600;
  color: var(--color-danger-text);
}

.stat-secondary {
  display: flex;
  flex-wrap: wrap;
  gap: 2px var(--space-3);
  margin-top: 2px;
}

.secondary-item {
  display: inline-flex;
  align-items: baseline;
  gap: 4px;
  min-width: 0;
  font-size: var(--font-size-xs);
  font-variant-numeric: tabular-nums;
}

.secondary-label {
  color: var(--color-text-muted);
  white-space: nowrap;
}

.secondary-value {
  font-weight: 500;
  color: var(--color-text-secondary);
  white-space: nowrap;
}

.secondary-item.is-alert .secondary-value {
  color: var(--color-danger-text);
}

.stat-sparkline {
  width: 100%;
  margin-top: var(--space-2);
}
</style>
