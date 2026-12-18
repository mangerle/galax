<template>
  <a-card class="mcp-card" :bordered="false">
    <template #title>
      <a-space>
        <span>工具</span>
        <span class="tool-count">({{ tools.length }})</span>
      </a-space>
    </template>

    <a-table
      :loading="loading"
      :dataSource="tools"
      :columns="toolColumns"
      rowKey="name"
      bordered
      :scroll="{ x: 640 }"
      :pagination="false"
    >
      <template #emptyText>
        <TableEmptyState
          title="暂无工具"
          description="当前 MCP 服务尚未加载到可用工具，请检查 OpenAPI 规范来源。"
        />
      </template>

      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'description'">
          <span v-if="record.description">{{ record.description }}</span>
          <span v-else class="muted-text">-</span>
        </template>
        <template v-else-if="column.key === 'args'">
          <div v-if="getToolArgs(record.inputSchema ?? record.input_schema).length > 0">
            <div
              v-for="arg in getToolArgs(record.inputSchema ?? record.input_schema)"
              :key="arg.name"
              class="tool-arg"
            >
              <code class="tool-arg-name">{{ arg.name }}</code>
              <span class="tool-arg-type">({{ arg.type }})</span>
              <StatusTag v-if="arg.required" tone="danger" class="tool-arg-required">必填</StatusTag>
              <span v-if="arg.description" class="tool-arg-desc">{{ arg.description }}</span>
            </div>
          </div>
          <span v-else class="muted-text">无参数</span>
        </template>
      </template>
    </a-table>
  </a-card>
</template>

<script setup lang="ts">
import type { McpToolInputSchema, McpToolItem } from '../../../types/console';
import StatusTag from '../../../components/StatusTag.vue';
import TableEmptyState from '../../../components/TableEmptyState.vue';

interface ToolArgItem {
  name: string;
  type: string;
  required: boolean;
  description: string;
}

defineProps<{
  loading: boolean;
  tools: McpToolItem[];
}>();

const toolColumns = [
  { title: '工具名称', dataIndex: 'name', key: 'name', width: 200 },
  { title: '描述', dataIndex: 'description', key: 'description' },
  { title: '参数', key: 'args' },
];

function getToolArgs(inputSchema?: McpToolInputSchema): ToolArgItem[] {
  if (!inputSchema?.properties) {
    return [];
  }
  const properties = inputSchema.properties;
  const requiredList = inputSchema.required || [];
  return Object.keys(properties).map((key) => {
    const property = properties[key] ?? {};
    return {
      name: key,
      type: property.type || 'any',
      required: requiredList.includes(key),
      description: property.description || '',
    };
  });
}
</script>

<style scoped>
.mcp-card {
  margin-bottom: var(--space-4);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-xl);
  box-shadow: var(--shadow-card);
}

.tool-count {
  color: var(--color-text-muted);
}

.tool-arg {
  margin-bottom: var(--space-1);
  font-size: var(--font-size-sm);
  line-height: 1.6;
}

.tool-arg:last-child {
  margin-bottom: 0;
}

.tool-arg-name {
  font-weight: 600;
  color: var(--color-violet);
}

.tool-arg-type {
  margin: 0 var(--space-1);
  color: var(--color-text-muted);
}

.tool-arg-required {
  margin-inline-end: var(--space-1);
  font-size: 11px;
}

.tool-arg-desc {
  color: var(--color-text-secondary);
}
</style>
