<template>
  <a-card class="info-card" :bordered="false">
    <template #title>
      <a-space>
        <span>工具</span>
        <span>({{ tools.length }})</span>
      </a-space>
    </template>

    <a-table
      :loading="loading"
      :dataSource="tools"
      :columns="toolColumns"
      rowKey="name"
      bordered
      :pagination="false"
    >
      <template #bodyCell="{ column, record }">
        <!-- 参数渲染 -->
        <template v-if="column.key === 'args'">
          <div v-if="getToolArgs(record.inputSchema ?? record.input_schema).length > 0">
            <div
              v-for="arg in getToolArgs(record.inputSchema ?? record.input_schema)"
              :key="arg.name"
              style="margin-bottom: 6px; font-size: 13px;"
            >
              <code style="font-weight: bold; color: #c41d7f;">{{ arg.name }}</code>
              <span style="color: #8c8c8c; margin: 0 4px;">({{ arg.type }})</span>
              <a-tag v-if="arg.required" color="red" size="small" style="font-size: 10px; padding: 0 4px;">必填</a-tag>
              <span style="margin-left: 8px; color: #595959;">{{ arg.description }}</span>
            </div>
          </div>
          <span v-else style="color: #bfbfbf;">无参数</span>
        </template>
      </template>
    </a-table>
  </a-card>
</template>

<script setup lang="ts">
interface ToolArgItem {
  name: string;
  type: string;
  required: boolean;
  description: string;
}

defineProps<{
  loading: boolean;
  tools: Record<string, any>[];
}>();

const toolColumns = [
  { title: '工具名称', dataIndex: 'name', key: 'name', width: '200px' },
  { title: '描述', dataIndex: 'description', key: 'description' },
  { title: '参数', key: 'args' },
];

// 解析 Tool 入参 Schema
const getToolArgs = (inputSchema: any): ToolArgItem[] => {
  if (!inputSchema || !inputSchema.properties) {
    return [];
  }
  const properties = inputSchema.properties;
  const requiredList = inputSchema.required || [];
  return Object.keys(properties).map((key) => {
    const prop = properties[key];
    return {
      name: key,
      type: prop.type || 'any',
      required: requiredList.includes(key),
      description: prop.description || '',
    };
  });
};
</script>

<style scoped>
.info-card {
  border-radius: 8px;
  box-shadow: 0 1px 3px rgba(0, 0, 0, 0.05);
  margin-bottom: 16px;
}

.info-card :deep(.ant-card-head) {
  border-bottom: 1px solid var(--color-border);
  font-weight: bold;
}
</style>
