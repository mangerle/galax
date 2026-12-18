<template>
  <div>
    <PageHeader title="MCP 管理">
      <template #extra>
        <ActionIconButton
          type="primary"
          :icon="PlusOutlined"
          tooltip="添加 MCP 服务"
          @click="showAddDrawer"
        />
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
      :loading="loading"
      @retry="fetchMcpServices"
    />
    <TableSkeleton
      v-else-if="loading && dataSource.length === 0"
      :columns="columns.length"
      :rows="5"
    />
    <template v-else>
      <ListSummaryBar
        :count="filteredDataSource.length"
        :filters="activeFilters"
        @remove="handleRemoveFilter"
        @clear="handleReset"
      />
      <a-table
        :loading="loading"
        :dataSource="filteredDataSource"
        :columns="columns"
        rowKey="id"
        size="middle"
        table-layout="fixed"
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

      <template #bodyCell="{ column, record, index }">
        <template v-if="column.key === 'seq'">
          <span class="numeric-text">{{ resolveRowNumber(pagination, index) }}</span>
        </template>
        <template v-else-if="column.key === 'id'">
          <button
            type="button"
            class="cell-link mono-text"
            :title="record.id"
            @click="openDetail(record as McpServiceSummary)"
          >
            {{ record.id }}
          </button>
        </template>

        <template v-else-if="column.key === 'health'">
          <a-tooltip :title="record.healthy ? '服务健康检查正常' : record.errorMsg || '服务当前不健康'">
            <StatusTag :tone="record.healthy ? 'success' : 'danger'" dot>
              {{ record.healthy ? '健康' : '异常' }}
            </StatusTag>
          </a-tooltip>
        </template>

        <template v-else-if="column.key === 'toolCount'">
          <span class="numeric-text">{{ record.toolCount ?? 0 }}</span>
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
          <EllipsisText :text="record.upstream" mono fallback="未关联" />
        </template>

        <template v-else-if="column.key === 'source'">
          <EllipsisText :text="formatOpenapiSource(record.openapi?.source)" mono />
        </template>

        <template v-else-if="column.key === 'action'">
          <a-space size="small">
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
    </template>

    <McpDetailDrawer
      :open="detailOpen"
      :service="detailRecord"
      @close="closeDetail"
    />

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
import { PlusOutlined } from '@ant-design/icons-vue';
import { computed, onMounted, ref } from 'vue';
import { message } from 'ant-design-vue';
import { mcpApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { formatOpenapiSource } from '../../utils/mcpSource';
import { TABLE_SEQ_COLUMN, resolveRowNumber } from '../../utils/tableOptions';
import { useConfigStatusStore } from '../../stores/configStatus';
import type {
  McpServicePayload,
  McpServiceSummary,
} from '../../types/console';
import { readQueryBoolean, readQueryString } from '../../utils/queryParams';
import { useDetailDrawer } from '../../composables/useDetailDrawer';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import McpDetailDrawer from './components/McpDetailDrawer.vue';
import McpFormDrawer from './components/McpFormDrawer.vue';
import ActionIconButton from '../../components/ActionIconButton.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import NoOnlineNodeState from '../../components/NoOnlineNodeState.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';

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
  patchApplied,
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
const { detailOpen, detailRecord, openDetail, closeDetail } =
  useDetailDrawer<McpServiceSummary>();

const columns = [
  { ...TABLE_SEQ_COLUMN },
  { title: '服务 ID', dataIndex: 'id', key: 'id', width: '18%', ellipsis: true },
  { title: '健康', key: 'health', width: '10%' },
  { title: '上游服务', dataIndex: 'upstream', key: 'upstream', width: '16%', ellipsis: true },
  { title: '规范来源', key: 'source', width: '19%', ellipsis: true },
  { title: '工具数', dataIndex: 'toolCount', key: 'toolCount', width: '9%', align: 'right' },
  { title: '启用', dataIndex: 'enabled', key: 'enabled', width: '9%', align: 'center' },
  { title: '操作', key: 'action', width: '13%' },
];

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const chips: Array<{ id: string; label: string; value: string }> = [];
  if (filter.name.trim()) {
    chips.push({ id: 'name', label: '服务 ID', value: filter.name.trim() });
  }
  if (filter.upstream.trim()) {
    chips.push({ id: 'upstream', label: '上游服务', value: filter.upstream.trim() });
  }
  if (filter.enabled !== undefined) {
    chips.push({ id: 'enabled', label: '启用状态', value: filter.enabled ? '启用' : '禁用' });
  }
  return chips;
});

function handleRemoveFilter(id: string): void {
  if (id === 'name') {
    patchApplied({ name: '' });
  } else if (id === 'upstream') {
    patchApplied({ upstream: '' });
  } else if (id === 'enabled') {
    patchApplied({ enabled: undefined });
  }
}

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

onMounted(() => {
  void fetchMcpServices();
});
</script>
