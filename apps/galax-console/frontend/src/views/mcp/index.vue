<template>
  <div>
    <PageHeader title="MCP 管理" description="将 OpenAPI 规范转换为 MCP 服务并管理工具暴露范围">
      <template #extra>
        <a-button type="primary" @click="showAddDrawer">添加 MCP 服务</a-button>
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchMcpServices"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="服务 ID">
          <a-input
            v-model:value="filterState.name"
            placeholder="服务 ID（例：petstore）"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
        <a-form-item label="上游服务">
          <a-input
            v-model:value="filterState.upstream"
            placeholder="上游服务"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
        <a-form-item label="是否启用">
          <a-select
            v-model:value="filterState.enabled"
            placeholder="全部状态"
            allow-clear
            @change="applyFilter"
          >
            <a-select-option :value="true">启用</a-select-option>
            <a-select-option :value="false">禁用</a-select-option>
          </a-select>
        </a-form-item>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchMcpServices" />
    <NoOnlineNodeState
      v-else-if="noOnlineNode"
      description="启动数据面网关后即可查看 MCP 服务的运行状态与工具能力。"
      @retry="fetchMcpServices"
    />
    <a-table
      v-else
      :loading="loading"
      :dataSource="filteredDataSource"
      :columns="columns"
      rowKey="id"
      size="middle"
      :scroll="{ x: 960 }"
      bordered
      :pagination="pagination"
    >
      <template #emptyText>
        <TableEmptyState
          title="暂无 MCP 服务"
          description="添加 MCP 服务并配置 OpenAPI 规范来源后，即可对外暴露工具能力。"
          action-text="添加 MCP 服务"
          @action="showAddDrawer"
        />
      </template>

      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'id'">
          <a-button type="link" size="small" class="service-link" @click="goDetail(record.id)">
            {{ record.id }}
          </a-button>
        </template>

        <template v-else-if="column.key === 'enabled'">
          <a-switch
            :checked="record.enabled"
            :loading="togglingIds.has(record.id)"
            :disabled="togglingIds.has(record.id)"
            size="small"
            @change="(checked: boolean | string | number) => handleToggleEnabled(record as McpServiceSummary, Boolean(checked))"
          />
        </template>

        <template v-else-if="column.key === 'upstream'">
          <span v-if="record.upstream">{{ record.upstream }}</span>
          <span v-else class="muted-text">未关联</span>
        </template>

        <template v-else-if="column.key === 'source'">
          <span class="cell-ellipsis" :title="formatSource(record.openapi?.source)">
            {{ formatSource(record.openapi?.source) }}
          </span>
        </template>

        <template v-else-if="column.key === 'action'">
          <a-space size="small">
            <a-button type="link" size="small" class="action-link" @click="goDetail(record.id)">
              详情
            </a-button>
            <a-button
              type="link"
              size="small"
              class="action-link"
              @click="showEditDrawer(record as McpServiceSummary)"
            >
              编辑
            </a-button>
            <a-popconfirm
              title="确定删除该 MCP 服务吗？"
              ok-text="删除"
              cancel-text="取消"
              @confirm="handleDelete(record.id)"
            >
              <a-button type="link" danger size="small" class="action-link">删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <McpFormDrawer
      :open="drawerVisible"
      :mode="drawerMode"
      :record="editingRecord"
      :submitting="submitting"
      @close="drawerVisible = false"
      @submit="handleDrawerSubmit"
    />
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, ref } from 'vue';
import { useRouter } from 'vue-router';
import { message } from 'ant-design-vue';
import { mcpApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { useConfigStatusStore } from '../../stores/configStatus';
import type {
  McpServicePayload,
  McpServiceSummary,
  OpenapiLocation,
} from '../../types/console';
import { readQueryBoolean, readQueryString } from '../../utils/queryParams';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import McpFormDrawer from './components/McpFormDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import NoOnlineNodeState from '../../components/NoOnlineNodeState.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';

const router = useRouter();
const configStatusStore = useConfigStatusStore();

interface McpListFilter {
  name: string;
  upstream: string;
  enabled: boolean | undefined;
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  scheduleApply,
  reset: handleReset,
  pagination,
} = useSyncedListFilter<McpListFilter>({
  initial: { name: '', upstream: '', enabled: undefined },
  codec: {
    decode: (query) => ({
      name: readQueryString(query, 'name'),
      upstream: readQueryString(query, 'upstream'),
      enabled: readQueryBoolean(query, 'enabled'),
    }),
    encode: (filter) => ({
      name: filter.name,
      upstream: filter.upstream,
      enabled: filter.enabled === undefined ? undefined : filter.enabled ? 'true' : 'false',
    }),
    keys: ['name', 'upstream', 'enabled'],
  },
});

const {
  loading,
  loadError,
  noOnlineNode,
  items: dataSource,
  load: fetchMcpServices,
} = useResourceList<McpServiceSummary>({
  fetchList: () => mcpApi.list(),
  errorMessage: '加载 MCP 服务列表失败',
  nodeAware: true,
});

const { submitting, runAction } = useMutationFeedback();
const togglingIds = ref<Set<string>>(new Set());
const drawerVisible = ref(false);
const drawerMode = ref<'create' | 'edit'>('create');
const editingRecord = ref<McpServiceSummary | null>(null);

const columns = [
  { title: '服务 ID', dataIndex: 'id', key: 'id', width: 220, ellipsis: true },
  { title: '上游服务', dataIndex: 'upstream', key: 'upstream', width: 220, ellipsis: true },
  { title: '规范来源', key: 'source', ellipsis: true },
  { title: '启用', dataIndex: 'enabled', key: 'enabled', width: 100, align: 'center' },
  { title: '操作', key: 'action', width: 220, align: 'center', fixed: 'right' },
];

const filteredDataSource = computed(() => {
  const filter = appliedFilter.value;
  const name = filter.name.trim().toLowerCase();
  const upstream = filter.upstream.trim().toLowerCase();
  return dataSource.value.filter((item) => {
    if (name && !item.id.toLowerCase().includes(name)) return false;
    if (upstream && !(item.upstream || '').toLowerCase().includes(upstream)) return false;
    if (filter.enabled !== undefined && item.enabled !== filter.enabled) return false;
    return true;
  });
});

function formatSource(source?: OpenapiLocation): string {
  if (!source) return '-';
  if (source.type === 'local') return `本地: ${source.path}`;
  if (source.type === 'remote') return `远程: ${source.url}`;
  return `内联文本 (${source.content.length} 字符)`;
}

function buildPayloadFromRecord(
  record: McpServiceSummary,
  enabled: boolean
): McpServicePayload {
  return {
    id: record.id,
    enabled,
    description: record.description ?? null,
    base_path: record.base_path ?? null,
    openapi: {
      source: record.openapi.source,
      include: record.openapi.include ?? [],
      exclude: record.openapi.exclude ?? [],
    },
    upstream: record.upstream ?? null,
  };
}

// 切换启用状态：先乐观更新界面，失败时回滚并提示
async function handleToggleEnabled(
  record: McpServiceSummary,
  checked: boolean
): Promise<void> {
  if (togglingIds.value.has(record.id)) return;
  const nextIds = new Set(togglingIds.value);
  nextIds.add(record.id);
  togglingIds.value = nextIds;

  const prevEnabled = record.enabled;
  record.enabled = checked;
  try {
    await mcpApi.update(record.id, buildPayloadFromRecord(record, checked));
    message.success(`已${checked ? '启用' : '禁用'} MCP 服务 [${record.id}]`);
    void configStatusStore.refresh();
  } catch (error) {
    record.enabled = prevEnabled;
    message.error(getErrorMessage(error, '切换失败'));
  } finally {
    const cleaned = new Set(togglingIds.value);
    cleaned.delete(record.id);
    togglingIds.value = cleaned;
  }
}

const showAddDrawer = () => {
  drawerMode.value = 'create';
  editingRecord.value = null;
  drawerVisible.value = true;
};

const showEditDrawer = (record: McpServiceSummary) => {
  drawerMode.value = 'edit';
  editingRecord.value = record;
  drawerVisible.value = true;
};

async function handleDrawerSubmit(payload: McpServicePayload): Promise<void> {
  const editing = drawerMode.value === 'edit';
  await runAction({
    action: () =>
      editing ? mcpApi.update(payload.id, payload) : mcpApi.create(payload),
    successMessage: editing ? '更新 MCP 服务成功' : '添加 MCP 服务成功',
    errorMessage: editing ? '更新 MCP 服务失败' : '添加 MCP 服务失败',
    onSuccess: async () => {
      drawerVisible.value = false;
      await fetchMcpServices();
    },
    refreshConfigStatus: true,
  });
}

async function handleDelete(id: string): Promise<void> {
  await runAction({
    action: () => mcpApi.remove(id),
    successMessage: `已删除 MCP 服务 [${id}]`,
    errorMessage: '删除 MCP 服务失败',
    onSuccess: fetchMcpServices,
    refreshConfigStatus: true,
  });
}

const goDetail = (id: string) => {
  router.push({ path: '/mcp/detail', query: { id } });
};

onMounted(() => {
  void fetchMcpServices();
});
</script>

<style scoped>
.service-link {
  padding: 0;
  font-weight: 600;
}
</style>
