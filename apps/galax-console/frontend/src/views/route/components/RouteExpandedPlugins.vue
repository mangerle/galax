<template>
  <div class="nested-table-panel">
    <h5 class="nested-table-title">已启用插件</h5>
    <a-table
      :loading="loading"
      :dataSource="plugins"
      :columns="pluginColumns"
      :pagination="false"
      :scroll="{ x: 640 }"
      size="small"
      bordered
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'action'">
          <a-button type="link" size="small" class="action-link" @click="emit('configure', record)">
            配置
          </a-button>
        </template>
      </template>
      <template #emptyText>
        <span class="empty-text">该路由暂未开启任何插件</span>
      </template>
    </a-table>
  </div>
</template>

<script setup lang="ts">
import type { PluginViewItem } from '../../../types/console';

withDefaults(
  defineProps<{
    plugins: PluginViewItem[];
    loading?: boolean;
  }>(),
  { loading: false }
);

const emit = defineEmits<{
  (e: 'configure', plugin: PluginViewItem): void;
}>();

const pluginColumns = [
  { title: '插件名称', dataIndex: 'title', key: 'title', width: 180 },
  { title: '分类', dataIndex: 'category', key: 'category', width: 120 },
  { title: '优先级', dataIndex: 'priority', key: 'priority', width: 100 },
  { title: '操作', key: 'action', width: 100 },
];
</script>

<style scoped>
.empty-text {
  color: var(--color-text-tertiary);
}
</style>
