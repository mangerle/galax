<template>
  <div class="filter-bar">
    <div v-if="$slots.default" class="filter-fields">
      <slot />
    </div>
    <div class="filter-actions">
      <slot name="actions" />
      <a-button v-if="showReset" @click="emit('reset')">{{ resetText }}</a-button>
      <a-button v-if="showSearch" type="primary" @click="emit('search')">{{ searchText }}</a-button>
      <RefreshButton
        :loading="refreshLoading"
        :tooltip="refreshTooltip"
        @click="emit('refresh')"
      />
    </div>
  </div>
</template>

<script setup lang="ts">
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
    resetText: '重置',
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
  align-items: flex-end;
  justify-content: space-between;
  gap: 16px 24px;
  flex-wrap: wrap;
  padding: 16px 20px;
  margin-bottom: 20px;
  background: var(--color-bg-subtle);
  border: 1px solid var(--color-border);
  border-radius: 10px;
}

.filter-fields {
  flex: 1 1 560px;
  min-width: 0;
}

.filter-actions {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
  flex-shrink: 0;
}

.filter-fields :deep(.ant-form-item) {
  margin-bottom: 0;
}

@media (max-width: 768px) {
  .filter-bar {
    padding: 12px 14px;
  }

  .filter-actions {
    width: 100%;
    justify-content: flex-end;
  }
}
</style>
