<template>
  <div>
    <PageHeader title="静态站点">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">新增静态站点</a-button>
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchSites"
    >
      <a-form layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="关键字">
          <a-input
            v-model:value="filterState.keyword"
            placeholder="站点 ID / 根目录 / 首页文件"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchSites" />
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
        :scroll="{ x: 1100 }"
        bordered
        :pagination="pagination"
      >
      <template #emptyText>
        <TableEmptyState
          title="暂无静态站点"
          description="新增静态站点后，可在路由配置中通过 static://<站点 ID> 引用。"
          action-text="新增静态站点"
          @action="showCreateDrawer"
        />
      </template>

      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'id'">
          <EllipsisText :text="record.id" mono />
        </template>
        <template v-else-if="column.key === 'root'">
          <EllipsisText :text="record.root" mono />
        </template>
        <template v-else-if="column.key === 'index'">
          <span class="mono-text">{{ record.index }}</span>
        </template>
        <template v-else-if="column.key === 'spa'">
          <StatusTag :tone="record.spa_fallback ? 'success' : 'neutral'" :dot="record.spa_fallback">
            {{ record.spa_fallback ? '开启' : '关闭' }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'precompressed'">
          <a-space v-if="record.precompressed?.length" size="small" wrap>
            <StatusTag v-for="encoding in record.precompressed" :key="encoding" tone="primary">
              {{ encoding }}
            </StatusTag>
          </a-space>
          <span v-else>-</span>
        </template>
        <template v-else-if="column.key === 'cacheRules'">
          <span class="numeric-text">{{ (record.cache_control ?? []).length }} 条</span>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space size="small">
            <a-button type="link" size="small" class="action-link" @click="showEditDrawer(record)">
              编辑
            </a-button>
            <a-popconfirm
              title="确定删除该静态站点吗？仍被路由引用时将无法删除"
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

    <StaticSiteFormDrawer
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
import { computed, onMounted, ref } from 'vue';
import { staticSiteApi } from '../../api/console';
import type { StaticSiteConfig } from '../../types/console';
import { readQueryString } from '../../utils/queryParams';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import StaticSiteFormDrawer from './components/StaticSiteFormDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  scheduleApply,
  reset: handleReset,
  patchApplied,
  pagination,
} = useSyncedListFilter<{ keyword: string }>({
  initial: { keyword: '' },
  codec: {
    decode: (query) => ({ keyword: readQueryString(query, 'keyword') }),
    encode: (filter) => ({ keyword: filter.keyword }),
    keys: ['keyword'],
  },
});

const {
  loading,
  loadError,
  items: dataSource,
  load: fetchSites,
} = useResourceList<StaticSiteConfig>({
  fetchList: () => staticSiteApi.list(),
  errorMessage: '加载静态站点失败',
});

const { submitting, runAction } = useMutationFeedback();
const drawerVisible = ref(false);
const drawerMode = ref<'add' | 'edit'>('add');
const editingId = ref('');
const editingRecord = ref<StaticSiteConfig | null>(null);

const columns = [
  { title: '站点 ID', dataIndex: 'id', key: 'id', width: 160, ellipsis: true },
  { title: '根目录 (root)', dataIndex: 'root', key: 'root', width: 300, ellipsis: true },
  { title: '首页文件', dataIndex: 'index', key: 'index', width: 130 },
  { title: 'SPA 回退', key: 'spa', width: 100 },
  { title: '预压缩', key: 'precompressed', width: 130 },
  { title: '缓存规则', key: 'cacheRules', width: 100 },
  { title: '操作', key: 'action', width: 140, fixed: 'right' },
];

const activeFilters = computed(() => {
  const keyword = appliedFilter.value.keyword.trim();
  return keyword ? [{ id: 'keyword', label: '关键字', value: keyword }] : [];
});

function handleRemoveFilter(id: string): void {
  if (id === 'keyword') {
    patchApplied({ keyword: '' });
  }
}

const filteredDataSource = computed(() => {
  const query = appliedFilter.value.keyword.trim().toLowerCase();
  if (!query) return dataSource.value;
  return dataSource.value.filter((site) => {
    const id = (site.id ?? '').toLowerCase();
    const root = (site.root ?? '').toLowerCase();
    const index = (site.index ?? '').toLowerCase();
    return id.includes(query) || root.includes(query) || index.includes(query);
  });
});

const showCreateDrawer = () => {
  drawerMode.value = 'add';
  editingId.value = '';
  editingRecord.value = null;
  drawerVisible.value = true;
};

const showEditDrawer = (record: StaticSiteConfig) => {
  drawerMode.value = 'edit';
  editingId.value = record.id;
  editingRecord.value = record;
  drawerVisible.value = true;
};

async function handleSubmit(payload: StaticSiteConfig): Promise<void> {
  const adding = drawerMode.value === 'add';
  await runAction({
    action: () =>
      adding ? staticSiteApi.create(payload) : staticSiteApi.update(editingId.value, payload),
    successMessage: adding ? '创建静态站点成功' : '更新静态站点成功',
    errorMessage: '保存静态站点失败',
    onSuccess: async () => {
      drawerVisible.value = false;
      await fetchSites();
    },
    refreshConfigStatus: true,
  });
}

async function handleDelete(id: string): Promise<void> {
  await runAction({
    action: () => staticSiteApi.remove(id),
    successMessage: '删除静态站点成功',
    errorMessage: '删除静态站点失败',
    onSuccess: fetchSites,
    refreshConfigStatus: true,
  });
}

onMounted(() => {
  void fetchSites();
});
</script>

