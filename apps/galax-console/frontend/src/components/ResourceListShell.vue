<template>
  <LoadFailure v-if="loadError" :message="loadError" @retry="emit('retry')" />
  <NoOnlineNodeState
    v-else-if="noOnlineNode"
    :description="noOnlineDescription"
    :loading="loading"
    @retry="emit('retry')"
  />
  <TableSkeleton
    v-else-if="loading && rawCount === 0"
    :columns="skeletonColumns"
    :rows="skeletonRows"
  />
  <div v-else class="resource-list-shell">
    <div v-if="showMetaBar" class="resource-meta-bar">
      <div class="meta-left">
        <span class="meta-count">
          共 <strong>{{ count }}</strong> {{ unit }}
        </span>
        <span v-if="extra" class="meta-extra">{{ extra }}</span>
      </div>
      <div v-if="filters.length > 0" class="meta-filters">
        <StatusTag
          v-for="filter in filters"
          :key="filter.id"
          tone="primary"
          class="meta-chip"
        >
          <span>{{ filter.label }}：{{ filter.value }}</span>
          <button
            type="button"
            class="chip-close"
            :aria-label="`移除筛选条件 ${filter.label} ${filter.value}`"
            @click="emit('remove-filter', filter.id)"
          >
            <CloseOutlined />
          </button>
        </StatusTag>
        <a-button
          v-if="filters.length > 1"
          type="link"
          size="small"
          class="action-link"
          @click="emit('clear-filters')"
        >
          清除全部
        </a-button>
      </div>
    </div>
    <slot />
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import { CloseOutlined } from '@ant-design/icons-vue';
import LoadFailure from './LoadFailure.vue';
import NoOnlineNodeState from './NoOnlineNodeState.vue';
import StatusTag from './StatusTag.vue';
import TableSkeleton from './TableSkeleton.vue';

export interface ActiveFilterChip {
  id: string;
  label: string;
  value: string;
}

const props = withDefaults(
  defineProps<{
    loading: boolean;
    loadError: string;
    noOnlineNode?: boolean;
    noOnlineDescription?: string;
    /** 原始未筛选数据条数，用于区分首次加载骨架屏与刷新加载态 */
    rawCount: number;
    /** 当前展示条数 */
    count: number;
    unit?: string;
    extra?: string;
    filters?: ActiveFilterChip[];
    skeletonColumns?: number;
    skeletonRows?: number;
  }>(),
  {
    noOnlineNode: false,
    noOnlineDescription: '',
    unit: '条结果',
    extra: '',
    filters: () => [],
    skeletonColumns: 5,
    skeletonRows: 5,
  }
);

const emit = defineEmits<{
  (e: 'retry'): void;
  (e: 'remove-filter', id: string): void;
  (e: 'clear-filters'): void;
}>();

const showMetaBar = computed(
  () => props.rawCount > 0 || props.filters.length > 0 || Boolean(props.extra)
);
</script>

<style scoped>
.resource-list-shell {
  display: flex;
  flex-direction: column;
  gap: var(--space-2);
}

.resource-meta-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-2) var(--space-3);
  flex-wrap: wrap;
  min-height: 24px;
  padding: 0 2px;
  font-size: var(--font-size-xs);
  color: var(--color-text-tertiary);
}

.meta-left {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
}

.meta-count strong {
  font-weight: 600;
  color: var(--color-text-heading);
  font-variant-numeric: tabular-nums;
}

.meta-extra {
  color: var(--color-text-muted);
}

.meta-extra::before {
  margin-right: var(--space-2);
  content: '·';
}

.meta-filters {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
}

.meta-chip {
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
