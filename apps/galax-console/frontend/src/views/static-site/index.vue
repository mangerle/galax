<template>
  <div>
    <PageHeader title="静态站点">
      <template #extra>
        <ActionIconButton
          type="primary"
          :icon="PlusOutlined"
          tooltip="新增静态站点"
          @click="showCreateDrawer"
        />
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchSites"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="关键字">
          <a-input
            v-model:value="filterState.keyword"
            placeholder="站点 ID / 根目录 / 首页文件"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
        <a-form-item label="SPA 回退">
          <a-select
            v-model:value="filterState.spaFallback"
            placeholder="全部状态"
            allow-clear
            @change="applyFilter"
          >
            <a-select-option :value="true">开启</a-select-option>
            <a-select-option :value="false">关闭</a-select-option>
          </a-select>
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
        table-layout="fixed"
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

      <template #bodyCell="{ column, record, index }">
        <template v-if="column.key === 'seq'">
          <span class="numeric-text">{{ resolveRowNumber(pagination, index) }}</span>
        </template>
        <template v-else-if="column.key === 'id'">
          <button
            type="button"
            class="cell-link mono-text"
            :title="record.id"
            @click="openDetail(record as StaticSiteConfig)"
          >
            {{ record.id }}
          </button>
        </template>
        <template v-else-if="column.key === 'root'">
          <EllipsisText :text="record.root" mono />
        </template>
        <template v-else-if="column.key === 'index'">
          <EllipsisText :text="record.index" mono />
        </template>
        <template v-else-if="column.key === 'spa'">
          <StatusTag :tone="record.spa_fallback ? 'success' : 'neutral'" :dot="record.spa_fallback">
            {{ record.spa_fallback ? '开启' : '关闭' }}
          </StatusTag>
        </template>
        <template v-else-if="column.key === 'precompressed'">
          <EllipsisText :text="precompressedText(record)" mono fallback="-" />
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

    <AppDrawer
      :open="detailOpen"
      :title="detailTitle"
      size="lg"
      @close="closeDetail"
    >
      <StaticSiteDetailPanel v-if="detailRecord" :record="detailRecord" />
    </AppDrawer>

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
import { PlusOutlined } from '@ant-design/icons-vue';
import { computed, onMounted, ref } from 'vue';
import { staticSiteApi } from '../../api/console';
import type { StaticSiteConfig } from '../../types/console';
import { readQueryBoolean, readQueryString } from '../../utils/queryParams';
import { TABLE_SEQ_COLUMN, resolveRowNumber } from '../../utils/tableOptions';
import { useDetailDrawer } from '../../composables/useDetailDrawer';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import StaticSiteDetailPanel from './components/StaticSiteDetailPanel.vue';
import StaticSiteFormDrawer from './components/StaticSiteFormDrawer.vue';
import ActionIconButton from '../../components/ActionIconButton.vue';
import AppDrawer from '../../components/AppDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import FilterBar from '../../components/FilterBar.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';

interface StaticSiteListFilter {
  keyword: string;
  spaFallback: boolean | undefined;
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  scheduleApply,
  reset: handleReset,
  patchApplied,
  pagination,
} = useSyncedListFilter<StaticSiteListFilter>({
  initial: { keyword: '', spaFallback: undefined },
  codec: {
    decode: (query) => ({
      keyword: readQueryString(query, 'keyword'),
      spaFallback: readQueryBoolean(query, 'spaFallback'),
    }),
    encode: (filter) => ({
      keyword: filter.keyword,
      spaFallback:
        filter.spaFallback === undefined ? undefined : filter.spaFallback ? 'true' : 'false',
    }),
    keys: ['keyword', 'spaFallback'],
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

const { detailOpen, detailRecord, openDetail, closeDetail } =
  useDetailDrawer<StaticSiteConfig>();
const detailTitle = computed(() =>
  detailRecord.value ? `静态站点详情：${detailRecord.value.id}` : '静态站点详情'
);

const columns = [
  { ...TABLE_SEQ_COLUMN },
  { title: '站点 ID', dataIndex: 'id', key: 'id', width: '14%', ellipsis: true },
  { title: '根目录 (root)', dataIndex: 'root', key: 'root', width: '22%', ellipsis: true },
  { title: '首页文件', dataIndex: 'index', key: 'index', width: '11%', ellipsis: true },
  { title: 'SPA 回退', key: 'spa', width: '11%' },
  { title: '预压缩', key: 'precompressed', width: '11%', ellipsis: true },
  { title: '缓存规则', key: 'cacheRules', width: '12%' },
  { title: '操作', key: 'action', width: '13%' },
];

function precompressedText(record: StaticSiteConfig): string {
  return (record.precompressed ?? []).join(', ');
}

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const list: Array<{ id: string; label: string; value: string }> = [];
  if (filter.keyword.trim()) {
    list.push({ id: 'keyword', label: '关键字', value: filter.keyword.trim() });
  }
  if (filter.spaFallback !== undefined) {
    list.push({
      id: 'spaFallback',
      label: 'SPA 回退',
      value: filter.spaFallback ? '开启' : '关闭',
    });
  }
  return list;
});

function handleRemoveFilter(id: string): void {
  if (id === 'keyword') {
    patchApplied({ keyword: '' });
  } else if (id === 'spaFallback') {
    patchApplied({ spaFallback: undefined });
  }
}

const filteredDataSource = computed(() => {
  const filter = appliedFilter.value;
  const query = filter.keyword.trim().toLowerCase();
  return dataSource.value.filter((site) => {
    if (filter.spaFallback !== undefined && site.spa_fallback !== filter.spaFallback) {
      return false;
    }
    if (!query) return true;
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

