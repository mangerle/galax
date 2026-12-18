<template>
  <div class="list-summary">
    <div class="summary-left">
      <span class="summary-count">共 <strong>{{ count }}</strong> {{ unit }}</span>
      <span v-if="extra" class="summary-extra">{{ extra }}</span>
    </div>
    <div v-if="filters.length > 0" class="summary-filters">
      <StatusTag
        v-for="filter in filters"
        :key="filter.id"
        tone="primary"
        class="summary-chip"
      >
        <span>{{ filter.label }}：{{ filter.value }}</span>
        <button
          type="button"
          class="chip-close"
          :aria-label="`移除筛选条件 ${filter.label} ${filter.value}`"
          @click="emit('remove', filter.id)"
        >
          <CloseOutlined />
        </button>
      </StatusTag>
      <a-button
        v-if="filters.length > 1"
        type="link"
        size="small"
        class="action-link"
        @click="emit('clear')"
      >
        清除全部
      </a-button>
    </div>
  </div>
</template>

<script setup lang="ts">
import { CloseOutlined } from '@ant-design/icons-vue';
import StatusTag from './StatusTag.vue';

interface SummaryFilterItem {
  id: string;
  label: string;
  value: string;
}

withDefaults(
  defineProps<{
    count: number;
    unit?: string;
    extra?: string;
    filters?: SummaryFilterItem[];
  }>(),
  {
    unit: '条结果',
    extra: '',
    filters: () => [],
  }
);

const emit = defineEmits<{
  (e: 'remove', id: string): void;
  (e: 'clear'): void;
}>();
</script>

<style scoped>
.list-summary {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2) var(--space-3);
  flex-wrap: wrap;
  min-height: 26px;
  margin-bottom: var(--space-3);
  font-size: var(--font-size-sm);
  color: var(--color-text-tertiary);
}

.summary-left {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}

.summary-count strong {
  font-weight: 600;
  color: var(--color-text-heading);
  font-variant-numeric: tabular-nums;
}

.summary-extra {
  font-size: var(--font-size-xs);
  color: var(--color-text-muted);
}

.summary-extra::before {
  margin-right: var(--space-2);
  content: '·';
}

.summary-filters {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
}

.summary-chip {
  gap: 2px;
  padding-right: 3px;
}

.chip-close {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 16px;
  height: 16px;
  padding: 0;
  font-size: 10px;
  color: inherit;
  cursor: pointer;
  background: transparent;
  border: none;
  border-radius: 50%;
  opacity: 0.75;
  transition: background-color var(--transition-fast), opacity var(--transition-fast);
}

.chip-close:hover {
  background: var(--color-primary-soft);
  opacity: 1;
}

.chip-close:focus-visible {
  outline: 2px solid var(--color-primary);
  outline-offset: 1px;
  opacity: 1;
}
</style>
