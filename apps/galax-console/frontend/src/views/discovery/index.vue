<template>
  <div>
    <PageHeader title="服务来源">
      <template #extra>
        <ActionIconButton
          type="primary"
          :icon="PlusOutlined"
          tooltip="新增服务来源"
          @click="showAddDrawer"
        />
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchSources"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="来源 ID">
          <a-input
            v-model:value="filterState.name"
            placeholder="请输入来源 ID"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
        <a-form-item label="类型">
          <a-select
            v-model:value="filterState.type"
            placeholder="全部类型"
            allow-clear
            :options="typeOptions"
            @change="applyFilter"
          />
        </a-form-item>
        <a-form-item label="运行状态">
          <a-select
            v-model:value="filterState.status"
            placeholder="全部状态"
            allow-clear
            :options="statusOptions"
            @change="applyFilter"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchSources" />
    <NoOnlineNodeState
      v-else-if="noOnlineNode"
      description="启动数据面网关后即可查看服务来源运行状态并执行启停操作。"
      :loading="loading"
      @retry="fetchSources"
    />
    <TableSkeleton
      v-else-if="loading && dataSource.length === 0"
      :columns="columns.length"
      :rows="4"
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
          :title="emptyTitle"
          :description="emptyDescription"
          :action-text="activeFilters.length > 0 ? '重置筛选' : '新增服务来源'"
          @action="handleEmptyAction"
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
            @click="openDetail(record as DiscoverySourceSummary)"
          >
            {{ record.id }}
          </button>
        </template>
        <template v-else-if="column.key === 'type'">
          <StatusTag :tone="typeTone(record.type)">{{ record.type }}</StatusTag>
        </template>
        <template v-else-if="column.key === 'target'">
          <EllipsisText :text="sourceDetail(record)" mono />
        </template>
        <template v-else-if="column.key === 'enabled'">
          <a-switch
            :checked="record.enabled !== false"
            :loading="Boolean(togglingMap[record.id])"
            @change="(checked: boolean) => handleToggle(record, checked)"
          />
        </template>
        <template v-else-if="column.key === 'active'">
          <StatusTag v-if="record.enabled === false" tone="neutral">已停用</StatusTag>
          <a-tooltip
            v-else
            :title="
              record.active
                ? '当前查询节点的运行态已加载该服务来源'
                : '配置已保存，当前节点运行态尚未加载（可能正在热更新，稍后自动刷新）'
            "
          >
            <StatusTag :tone="record.active ? 'success' : 'warning'" dot>
              {{ record.active ? '已生效' : '未生效' }}
            </StatusTag>
          </a-tooltip>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space size="small">
            <a-button type="link" size="small" class="action-link" @click="showEditDrawer(record)">
              编辑
            </a-button>
            <a-popconfirm
              title="确定删除该服务来源吗？"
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

    <AppDrawer
      :open="detailOpen"
      :title="detailTitle"
      size="lg"
      @close="closeDetail"
    >
      <DiscoveryDetailPanel v-if="detailRecord" :record="detailRecord" />
    </AppDrawer>

    <DiscoveryFormDrawer
      :open="drawerVisible"
      :mode="drawerMode"
      :record="editingRecord"
      :submitting="submitting"
      @close="drawerVisible = false"
      @submit="handleSubmit"
    />
  </div>
</template>

<script setup lang="ts">
import { PlusOutlined } from '@ant-design/icons-vue';
import { computed, onMounted, onUnmounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { discoveryApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { useConfigStatusStore } from '../../stores/configStatus';
import type { DiscoverySourceSummary } from '../../types/console';
import { useDetailDrawer } from '../../composables/useDetailDrawer';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { readQueryOptionalString, readQueryString } from '../../utils/queryParams';
import { TABLE_SEQ_COLUMN, resolveRowNumber } from '../../utils/tableOptions';
import DiscoveryDetailPanel from './components/DiscoveryDetailPanel.vue';
import DiscoveryFormDrawer from './components/DiscoveryFormDrawer.vue';
import ActionIconButton from '../../components/ActionIconButton.vue';
import AppDrawer from '../../components/AppDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import FilterBar from '../../components/FilterBar.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import NoOnlineNodeState from '../../components/NoOnlineNodeState.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';

const {
  loading,
  loadError,
  noOnlineNode,
  items: dataSource,
  load: fetchSources,
} = useResourceList<DiscoverySourceSummary>({
  fetchList: () => discoveryApi.list(),
  errorMessage: '加载服务来源失败',
  nodeAware: true,
});

const configStatusStore = useConfigStatusStore();
type DiscoveryStatusFilter = 'active' | 'inactive' | 'disabled';

interface DiscoveryListFilter {
  name: string;
  type: string | undefined;
  status: DiscoveryStatusFilter | undefined;
}

const typeOptions = [
  { label: 'Static', value: 'Static' },
  { label: 'Nacos', value: 'Nacos' },
  { label: 'Eureka', value: 'Eureka' },
  { label: 'Dns', value: 'Dns' },
];

const statusOptions: Array<{ label: string; value: DiscoveryStatusFilter }> = [
  { label: '已生效', value: 'active' },
  { label: '未生效', value: 'inactive' },
  { label: '已停用', value: 'disabled' },
];

const statusLabelMap: Record<DiscoveryStatusFilter, string> = {
  active: '已生效',
  inactive: '未生效',
  disabled: '已停用',
};

function normalizeStatus(raw: string | undefined): DiscoveryStatusFilter | undefined {
  if (raw === 'active' || raw === 'inactive' || raw === 'disabled') {
    return raw;
  }
  return undefined;
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  scheduleApply,
  reset: handleReset,
  patchApplied,
  pagination,
} = useSyncedListFilter<DiscoveryListFilter>({
  initial: { name: '', type: undefined, status: undefined },
  codec: {
    decode: (query) => ({
      name: readQueryString(query, 'name'),
      type: readQueryOptionalString(query, 'type'),
      status: normalizeStatus(readQueryOptionalString(query, 'status')),
    }),
    encode: (filter) => ({
      name: filter.name,
      type: filter.type,
      status: filter.status,
    }),
    keys: ['name', 'type', 'status'],
  },
});
const { submitting, runAction } = useMutationFeedback();
let activeRefreshTimer: ReturnType<typeof setTimeout> | null = null;
const togglingMap = reactive<Record<string, boolean>>({});
const drawerVisible = ref(false);
const drawerMode = ref<'add' | 'edit'>('add');
const editingId = ref('');
const editingRecord = ref<DiscoverySourceSummary | null>(null);

const { detailOpen, detailRecord, openDetail, closeDetail } =
  useDetailDrawer<DiscoverySourceSummary>();
const detailTitle = computed(() =>
  detailRecord.value ? `服务来源详情：${detailRecord.value.id}` : '服务来源详情'
);

const columns = [
  { ...TABLE_SEQ_COLUMN },
  { title: '来源 ID', dataIndex: 'id', key: 'id', width: '17%', ellipsis: true },
  { title: '类型', dataIndex: 'type', key: 'type', width: '11%' },
  { title: '连接目标', key: 'target', width: '29%', ellipsis: true },
  { title: '启用', key: 'enabled', width: '10%', align: 'center' },
  { title: '运行状态', key: 'active', width: '14%' },
  { title: '操作', key: 'action', width: '13%' },
];

const sourceDetail = (record: DiscoverySourceSummary): string => {
  const config = (record.config ?? {}) as Record<string, unknown>;
  if (record.type === 'Nacos') {
    return String(config.server_addr ?? '');
  }
  if (record.type === 'Dns') {
    return `${String(config.domain ?? '')}:${String(config.port ?? '80/443')}`;
  }
  if (record.type === 'Eureka') {
    const urls = Array.isArray(config.service_urls) ? config.service_urls : [];
    return urls.map((url) => String(url)).join(', ');
  }
  const services =
    config.services && typeof config.services === 'object'
      ? (config.services as Record<string, unknown>)
      : {};
  return `${Object.keys(services).length} 个静态服务`;
};

const filteredDataSource = computed(() => {
  const filter = appliedFilter.value;
  const name = filter.name.trim().toLowerCase();
  return dataSource.value.filter((record) => {
    if (name && !record.id.toLowerCase().includes(name)) {
      return false;
    }
    if (filter.type && record.type !== filter.type) {
      return false;
    }
    if (filter.status === 'disabled' && record.enabled !== false) {
      return false;
    }
    if (filter.status === 'active' && !(record.enabled !== false && record.active)) {
      return false;
    }
    if (filter.status === 'inactive' && !(record.enabled !== false && !record.active)) {
      return false;
    }
    return true;
  });
});

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const list: Array<{ id: string; label: string; value: string }> = [];
  if (filter.name.trim()) {
    list.push({ id: 'name', label: '来源 ID', value: filter.name.trim() });
  }
  if (filter.type) {
    list.push({ id: 'type', label: '类型', value: filter.type });
  }
  if (filter.status) {
    list.push({ id: 'status', label: '运行状态', value: statusLabelMap[filter.status] });
  }
  return list;
});

const emptyTitle = computed(() =>
  dataSource.value.length === 0 ? '暂无服务来源' : '没有匹配的服务来源'
);

const emptyDescription = computed(() =>
  dataSource.value.length === 0
    ? '新增服务来源后，网关会自动同步其服务列表并生成动态路由。'
    : '调整筛选条件后重试。'
);

function handleRemoveFilter(id: string): void {
  if (id === 'name') {
    patchApplied({ name: '' });
  } else if (id === 'type') {
    patchApplied({ type: undefined });
  } else if (id === 'status') {
    patchApplied({ status: undefined });
  }
}

function handleEmptyAction(): void {
  if (activeFilters.value.length > 0) {
    handleReset();
  } else {
    showAddDrawer();
  }
}

// 配置写入后网关热更新存在短暂延迟，稍后再刷新一次以同步运行态生效状态
function scheduleActiveRefresh(): void {
  if (activeRefreshTimer !== null) {
    clearTimeout(activeRefreshTimer);
  }
  activeRefreshTimer = setTimeout(() => {
    activeRefreshTimer = null;
    void fetchSources();
  }, 800);
}

const typeTone = (type: string): 'primary' | 'violet' | 'success' | 'warning' => {
  switch (type) {
    case 'Nacos':
      return 'primary';
    case 'Dns':
      return 'violet';
    case 'Eureka':
      return 'success';
    default:
      return 'warning';
  }
};

// 启停开关采用乐观更新：先切换界面状态，失败时回滚并提示
async function handleToggle(record: DiscoverySourceSummary, checked: boolean): Promise<void> {
  if (togglingMap[record.id]) return;
  const previousEnabled = record.enabled !== false;
  record.enabled = checked;
  togglingMap[record.id] = true;
  try {
    await discoveryApi.toggle(record.id, checked);
    message.success(`已${checked ? '启用' : '停用'}服务来源 [${record.id}]`);
    void configStatusStore.refresh();
    await fetchSources();
    scheduleActiveRefresh();
  } catch (error) {
    record.enabled = previousEnabled;
    message.error(getErrorMessage(error, '切换状态失败'));
  } finally {
    togglingMap[record.id] = false;
  }
}

const showAddDrawer = () => {
  drawerMode.value = 'add';
  editingId.value = '';
  editingRecord.value = null;
  drawerVisible.value = true;
};

const showEditDrawer = (record: DiscoverySourceSummary) => {
  drawerMode.value = 'edit';
  editingId.value = record.id;
  editingRecord.value = record;
  drawerVisible.value = true;
};

async function handleSubmit(payload: Record<string, unknown>): Promise<void> {
  const adding = drawerMode.value === 'add';
  await runAction({
    action: () =>
      adding ? discoveryApi.create(payload) : discoveryApi.update(editingId.value, payload),
    successMessage: adding ? '添加服务来源成功' : '更新服务来源成功',
    errorMessage: adding ? '添加服务来源失败' : '更新服务来源失败',
    onSuccess: async () => {
      drawerVisible.value = false;
      await fetchSources();
      scheduleActiveRefresh();
    },
    refreshConfigStatus: true,
  });
}

async function handleDelete(id: string): Promise<void> {
  await runAction({
    action: () => discoveryApi.remove(id),
    successMessage: '删除服务来源成功',
    errorMessage: '删除服务来源失败',
    onSuccess: async () => {
      await fetchSources();
      scheduleActiveRefresh();
    },
    refreshConfigStatus: true,
  });
}

onMounted(() => {
  void fetchSources();
});

onUnmounted(() => {
  if (activeRefreshTimer !== null) {
    clearTimeout(activeRefreshTimer);
  }
});
</script>

