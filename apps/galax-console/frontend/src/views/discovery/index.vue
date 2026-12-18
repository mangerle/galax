<template>
  <div>
    <PageHeader title="服务来源">
      <template #extra>
        <a-button type="primary" @click="showAddDrawer">新增服务来源</a-button>
        <RefreshButton :loading="loading" @click="fetchSources" />
      </template>
    </PageHeader>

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
      <ListSummaryBar :count="dataSource.length" />
      <a-table
        :loading="loading"
        :dataSource="dataSource"
        :columns="columns"
        rowKey="id"
        size="middle"
        :scroll="{ x: 840 }"
        bordered
        :pagination="pagination"
      >
      <template #emptyText>
        <TableEmptyState
          title="暂无服务来源"
          description="新增服务来源后，网关会自动同步其服务列表并生成动态路由。"
          action-text="新增服务来源"
          @action="showAddDrawer"
        />
      </template>

      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'id'">
          <EllipsisText :text="record.id" mono />
        </template>
        <template v-else-if="column.key === 'type'">
          <StatusTag :tone="typeTone(record.type)">{{ record.type }}</StatusTag>
        </template>
        <template v-else-if="column.key === 'detail'">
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
import { onMounted, onUnmounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { discoveryApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import { useConfigStatusStore } from '../../stores/configStatus';
import type { DiscoverySourceSummary } from '../../types/console';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import { useTablePaginationQuery } from '../../composables/useTablePaginationQuery';
import DiscoveryFormDrawer from './components/DiscoveryFormDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import EllipsisText from '../../components/EllipsisText.vue';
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
const { pagination } = useTablePaginationQuery();
const { submitting, runAction } = useMutationFeedback();
let activeRefreshTimer: ReturnType<typeof setTimeout> | null = null;
const togglingMap = reactive<Record<string, boolean>>({});
const drawerVisible = ref(false);
const drawerMode = ref<'add' | 'edit'>('add');
const editingId = ref('');
const editingRecord = ref<DiscoverySourceSummary | null>(null);

const columns = [
  { title: 'ID', dataIndex: 'id', key: 'id', width: 180, ellipsis: true },
  { title: '类型', dataIndex: 'type', key: 'type', width: 100 },
  { title: '详情', key: 'detail' },
  { title: '启用', key: 'enabled', width: 90 },
  { title: '运行状态', key: 'active', width: 100 },
  { title: '操作', key: 'action', width: 140, fixed: 'right' },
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
  return `服务数: ${Object.keys(services).length}`;
};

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

