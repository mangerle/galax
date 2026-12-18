<template>
  <div
    class="stat-card"
    :class="[`tone-${tone}`, `status-${status}`, { 'is-flat': flat }]"
  >
    <div v-if="icon" class="stat-icon" aria-hidden="true">
      <component :is="icon" />
    </div>
    <div class="stat-content">
      <div class="stat-label">{{ label }}</div>
      <slot>
        <div class="stat-value">
          <span>{{ value ?? '-' }}</span>
          <span v-if="unit" class="stat-unit">{{ unit }}</span>
        </div>
      </slot>
      <div v-if="hint" class="stat-hint">{{ hint }}</div>
    </div>
  </div>
</template>

<script setup lang="ts">
import type { Component } from 'vue';

/** 指标卡图标色系。 */
export type StatTone = 'primary' | 'success' | 'warning' | 'danger' | 'violet' | 'neutral';

/** 指标健康状态：用于阈值告警高亮。 */
export type StatStatus = 'normal' | 'warning' | 'danger';

withDefaults(
  defineProps<{
    label: string;
    value?: string | number;
    unit?: string;
    icon?: Component;
    tone?: StatTone;
    hint?: string;
    status?: StatStatus;
    /** 嵌入统一面板时使用无边框、无阴影的平铺样式 */
    flat?: boolean;
  }>(),
  {
    tone: 'neutral',
    status: 'normal',
    flat: false,
  }
);
</script>

<style scoped>
.stat-card {
  display: flex;
  align-items: flex-start;
  gap: var(--space-4);
  height: 100%;
  min-height: 88px;
  padding: var(--space-4) var(--space-5);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
  transition: border-color var(--transition-base), box-shadow var(--transition-base);
}

.stat-card:not(.is-flat):hover {
  border-color: var(--color-border-strong);
  box-shadow: var(--shadow-card-hover);
}

.stat-card.status-warning {
  border-color: var(--color-warning-border);
}

.stat-card.status-danger {
  border-color: var(--color-danger-border);
}

.stat-card.is-flat {
  height: auto;
  min-height: 0;
  padding: 0;
  background: transparent;
  border: none;
  border-radius: 0;
  box-shadow: none;
}

.stat-icon {
  display: flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
  width: 40px;
  height: 40px;
  font-size: 20px;
  border-radius: var(--radius-lg);
}

.stat-content {
  display: flex;
  flex-direction: column;
  flex: 1;
  min-width: 0;
}

.stat-label {
  margin-bottom: var(--space-1);
  font-size: var(--font-size-sm);
  color: var(--color-text-tertiary);
}

.stat-value {
  display: inline-flex;
  align-items: baseline;
  flex-wrap: wrap;
  gap: var(--space-1);
  font-size: var(--font-size-3xl);
  font-weight: 600;
  line-height: 1.25;
  color: var(--color-text-heading);
  font-variant-numeric: tabular-nums;
}

.status-warning .stat-value {
  color: var(--color-warning-text);
}

.status-danger .stat-value {
  color: var(--color-danger-text);
}

.stat-unit {
  font-size: var(--font-size-sm);
  font-weight: 500;
  color: var(--color-text-muted);
}

.stat-hint {
  margin-top: var(--space-1);
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
}

.status-warning .stat-hint {
  color: var(--color-warning-text);
}

.status-danger .stat-hint {
  color: var(--color-danger-text);
}

.tone-primary .stat-icon {
  color: var(--color-primary);
  background: var(--color-primary-soft);
}

.tone-success .stat-icon {
  color: var(--color-success-text);
  background: var(--color-success-soft);
}

.tone-warning .stat-icon {
  color: var(--color-warning-text);
  background: var(--color-warning-soft);
}

.tone-danger .stat-icon {
  color: var(--color-danger-text);
  background: var(--color-danger-soft);
}

.tone-violet .stat-icon {
  color: var(--color-violet-text);
  background: var(--color-violet-soft);
}

.tone-neutral .stat-icon {
  color: var(--color-text-secondary);
  background: var(--color-bg-muted);
}
</style>
