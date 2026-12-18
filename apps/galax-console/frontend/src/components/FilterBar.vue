<template>
  <div class="filter-bar">
    <div class="filter-fields">
      <slot />
    </div>
    <div class="filter-actions">
      <slot name="actions" />
      <ActionIconButton
        v-if="showReset"
        :icon="ClearOutlined"
        :tooltip="resetText"
        @click="emit('reset')"
      />
      <ActionIconButton
        v-if="showSearch"
        type="primary"
        :icon="SearchOutlined"
        :tooltip="searchText"
        @click="emit('search')"
      />
      <RefreshButton
        :loading="refreshLoading"
        :tooltip="refreshTooltip"
        @click="emit('refresh')"
      />
    </div>
  </div>
</template>

<script setup lang="ts">
import { ClearOutlined, SearchOutlined } from '@ant-design/icons-vue';
import ActionIconButton from './ActionIconButton.vue';
import RefreshButton from './RefreshButton.vue';

withDefaults(
  defineProps<{
    showSearch?: boolean;
    showReset?: boolean;
    searchText?: string;
    resetText?: string;
    refreshLoading?: boolean;
    refreshTooltip?: string;
  }>(),
  {
    showSearch: true,
    showReset: true,
    searchText: '查询',
    resetText: '重置筛选',
    refreshLoading: false,
    refreshTooltip: '刷新',
  }
);

const emit = defineEmits<{
  (e: 'search'): void;
  (e: 'reset'): void;
  (e: 'refresh'): void;
}>();
</script>

<style scoped>
.filter-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: var(--space-3) var(--space-4);
  flex-wrap: wrap;
  padding: var(--space-3) var(--space-4);
  margin-bottom: var(--space-4);
  background: var(--color-bg-container);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-lg);
  box-shadow: var(--shadow-xs);
}

.filter-fields {
  flex: 1 1 320px;
  min-width: 0;
}

.filter-fields :deep(.ant-form) {
  width: 100%;
}

.filter-fields :deep(.ant-form-inline) {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: var(--space-2) var(--space-4);
  width: 100%;
}

.filter-fields :deep(.ant-form-inline .ant-form-item) {
  flex: 1 1 200px;
  max-width: 340px;
  min-width: 0;
  margin: 0;
}

.filter-fields :deep(.ant-form-inline .ant-form-item-row) {
  flex-wrap: nowrap;
  align-items: center;
}

.filter-fields :deep(.ant-form-inline .ant-form-item-label) {
  flex: none;
  padding: 0;
}

.filter-fields :deep(.ant-form-inline .ant-form-item-label > label) {
  height: 34px;
  font-size: var(--font-size-sm);
  color: var(--color-text-secondary);
}

.filter-fields :deep(.ant-form-inline .ant-form-item-control) {
  flex: 1;
  min-width: 0;
}

.filter-fields :deep(.ant-form-inline .ant-form-item-control-input) {
  min-height: 0;
}

.filter-fields :deep(.ant-form-inline .ant-select) {
  width: 100%;
  min-width: 0;
}

.filter-fields :deep(.ant-form-item) {
  margin-bottom: 0;
}

.filter-actions {
  display: flex;
  align-items: center;
  gap: var(--space-2);
  flex-wrap: wrap;
  flex-shrink: 0;
  margin-left: auto;
}

@media (max-width: 768px) {
  .filter-bar {
    padding: var(--space-3);
  }

  .filter-fields :deep(.ant-form-inline .ant-form-item) {
    flex: 1 1 100%;
    max-width: none;
  }

  .filter-actions {
    width: 100%;
    justify-content: flex-end;
  }
}
</style>
