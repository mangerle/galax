<template>
  <div>
    <PageHeader title="域名管理" description="管理接入域名、HTTPS 协议模式与证书绑定关系">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">
          <template #icon><PlusOutlined /></template>
          新建域名
        </a-button>
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="refreshAll"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="关键字">
          <a-input
            v-model:value="filterState.keyword"
            placeholder="搜索域名或证书 ID"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
        <a-form-item label="HTTPS 模式">
          <a-select
            v-model:value="filterState.mode"
            placeholder="全部模式"
            allow-clear
            :options="httpsModeOptions"
            @change="applyFilter"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <ResourceListShell
      :loading="loading"
      :load-error="loadError"
      :raw-count="dataSource.length"
      :count="filteredDataSource.length"
      unit="个域名"
      :filters="activeFilters"
      :skeleton-columns="columns.length"
      :skeleton-rows="5"
      @retry="refreshAll"
      @remove-filter="handleRemoveFilter"
      @clear-filters="handleReset"
    >
      <a-table
        :loading="loading"
        :dataSource="filteredDataSource"
        :columns="columns"
        rowKey="host"
        size="middle"
        table-layout="fixed"
        :pagination="pagination"
      >
        <template #emptyText>
          <TableEmptyState
            :title="emptyTitle"
            :description="emptyDescription"
            :action-text="activeFilters.length > 0 ? '重置筛选' : '创建域名'"
            @action="handleEmptyAction"
          />
        </template>

        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'host'">
            <div class="copy-cell">
              <EllipsisText :text="record.host" mono />
              <CopyButton :text="record.host" icon-only label="复制域名" />
            </div>
          </template>
          <template v-else-if="column.key === 'https_mode'">
            <StatusTag v-if="record.https_mode === 'force'" tone="danger" dot truncate>强制 HTTPS</StatusTag>
            <StatusTag v-else-if="record.https_mode === 'on'" tone="success" dot>HTTPS</StatusTag>
            <StatusTag v-else tone="primary">HTTP</StatusTag>
          </template>
          <template v-else-if="column.key === 'certStatus'">
            <StatusTag v-if="record.https_mode !== 'off'" tone="success" dot>已绑定</StatusTag>
            <StatusTag v-else tone="neutral">未绑定证书</StatusTag>
          </template>
          <template v-else-if="column.key === 'certName'">
            <EllipsisText
              v-if="record.https_mode !== 'off'"
              :text="record.certificate_id || '默认证书'"
              mono
            />
            <span v-else class="muted-text">-</span>
          </template>
          <template v-else-if="column.key === 'mtls'">
            <StatusTag v-if="record.client_auth?.mode === 'required'" tone="danger" dot>
              强制 mTLS
            </StatusTag>
            <StatusTag v-else-if="record.client_auth?.mode === 'optional'" tone="warning" dot>
              可选 mTLS
            </StatusTag>
            <span v-else class="muted-text">-</span>
          </template>
          <template v-else-if="column.key === 'action'">
            <a-space size="small">
              <a-button type="link" size="small" class="action-link" @click="showEditDrawer(record)">
                编辑
              </a-button>
              <a-popconfirm
                title="确定删除该域名吗？"
                ok-text="删除"
                cancel-text="取消"
                @confirm="handleDelete(record.host)"
              >
                <a-button type="link" size="small" class="action-link" danger>删除</a-button>
              </a-popconfirm>
            </a-space>
          </template>
        </template>
      </a-table>
    </ResourceListShell>

    <DomainFormDrawer
      :open="drawerState.visible"
      :is-edit="drawerState.isEdit"
      :record="drawerState.record"
      :certificate-options="certificateOptions"
      :submitting="submitting"
      @close="closeDrawer"
      @submit="handleDrawerSubmit"
    />
  </div>
</template>

<script lang="ts" setup>
import { PlusOutlined } from '@ant-design/icons-vue';
import { computed, onMounted, reactive, ref } from 'vue';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { readQueryOptionalString, readQueryString } from '../../utils/queryParams';
import { certificateApi, domainApi } from '../../api/console';
import type { DomainConfig } from '../../types/console';
import PageHeader from '../../components/PageHeader.vue';
import CopyButton from '../../components/CopyButton.vue';
import FilterBar from '../../components/FilterBar.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ResourceListShell from '../../components/ResourceListShell.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import DomainFormDrawer from './components/DomainFormDrawer.vue';

type HttpsModeFilter = 'off' | 'on' | 'force';

interface DomainListFilter {
  keyword: string;
  mode: HttpsModeFilter | undefined;
}

const httpsModeOptions: Array<{ label: string; value: HttpsModeFilter }> = [
  { label: 'HTTP', value: 'off' },
  { label: 'HTTPS', value: 'on' },
  { label: '强制 HTTPS', value: 'force' },
];

function normalizeHttpsMode(raw: string | undefined): HttpsModeFilter | undefined {
  if (raw === 'off' || raw === 'on' || raw === 'force') {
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
} = useSyncedListFilter<DomainListFilter>({
  initial: { keyword: '', mode: undefined },
  codec: {
    decode: (query) => ({
      keyword: readQueryString(query, 'keyword'),
      mode: normalizeHttpsMode(readQueryOptionalString(query, 'mode')),
    }),
    encode: (filter) => ({ keyword: filter.keyword, mode: filter.mode }),
    keys: ['keyword', 'mode'],
  },
});

const {
  loading,
  loadError,
  items: dataSource,
  load: fetchDomains,
} = useResourceList<DomainConfig>({
  fetchList: () => domainApi.list(),
  errorMessage: '加载域名列表失败',
});

const { submitting, runAction } = useMutationFeedback();
const certificateOptions = ref<Array<{ label: string; value: string }>>([]);

const HTTPS_MODE_TEXT: Record<string, string> = {
  off: 'HTTP',
  on: 'HTTPS',
  force: '强制 HTTPS',
};

const filteredDataSource = computed(() => {
  const filter = appliedFilter.value;
  const query = filter.keyword.trim().toLowerCase();
  return dataSource.value.filter((record) => {
    if (filter.mode && record.https_mode !== filter.mode) {
      return false;
    }
    if (query) {
      const haystack = `${record.host} ${record.certificate_id || ''}`.toLowerCase();
      if (!haystack.includes(query)) {
        return false;
      }
    }
    return true;
  });
});

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const list: Array<{ id: string; label: string; value: string }> = [];
  if (filter.keyword.trim()) {
    list.push({ id: 'keyword', label: '关键字', value: filter.keyword.trim() });
  }
  if (filter.mode) {
    list.push({
      id: 'mode',
      label: 'HTTPS 模式',
      value: HTTPS_MODE_TEXT[filter.mode] || filter.mode,
    });
  }
  return list;
});

const emptyTitle = computed(() =>
  dataSource.value.length === 0 ? '暂无域名配置' : '没有匹配的域名配置'
);

const emptyDescription = computed(() =>
  dataSource.value.length === 0
    ? '创建域名并绑定证书后，可为网关开启 HTTPS 或强制 HTTPS 跳转。'
    : '调整筛选条件后重试。'
);

function handleRemoveFilter(id: string): void {
  if (id === 'keyword') {
    patchApplied({ keyword: '' });
  } else if (id === 'mode') {
    patchApplied({ mode: undefined });
  }
}

function handleEmptyAction(): void {
  if (activeFilters.value.length > 0) {
    handleReset();
  } else {
    showCreateDrawer();
  }
}

const columns = [
  { title: '域名', dataIndex: 'host', key: 'host', width: '27%', ellipsis: true },
  { title: 'HTTPS 模式', key: 'https_mode', width: '13%' },
  { title: '证书状态', key: 'certStatus', width: '12%' },
  { title: '关联证书', key: 'certName', width: '23%', ellipsis: true },
  { title: '客户端 mTLS', key: 'mtls', width: '13%' },
  { title: '操作', key: 'action', width: '12%' },
];

const drawerState = reactive<{
  visible: boolean;
  isEdit: boolean;
  editName: string;
  record: DomainConfig | null;
}>({
  visible: false,
  isEdit: false,
  editName: '',
  record: null,
});

async function loadCertificateNames(): Promise<void> {
  try {
    const certNames = (await certificateApi.listNames()) || [];
    certificateOptions.value = certNames.map((id) => ({ label: id, value: id }));
  } catch {
    certificateOptions.value = [];
  }
}

async function refreshAll(): Promise<void> {
  await Promise.all([fetchDomains(), loadCertificateNames()]);
}

const showCreateDrawer = () => {
  drawerState.visible = true;
  drawerState.isEdit = false;
  drawerState.editName = '';
  drawerState.record = null;
};

const showEditDrawer = (record: DomainConfig) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.host;
  drawerState.record = record;
};

const closeDrawer = () => {
  drawerState.visible = false;
};

async function handleDelete(host: string): Promise<void> {
  await runAction({
    action: () => domainApi.remove(host),
    successMessage: '删除域名成功',
    errorMessage: '删除域名失败',
    onSuccess: fetchDomains,
    refreshConfigStatus: true,
  });
}

async function handleDrawerSubmit(payload: DomainConfig): Promise<void> {
  const editing = drawerState.isEdit;
  await runAction({
    action: () =>
      editing ? domainApi.update(drawerState.editName, payload) : domainApi.create(payload),
    successMessage: editing ? '更新域名配置成功' : '创建域名成功',
    errorMessage: '保存域名失败',
    onSuccess: async () => {
      closeDrawer();
      await fetchDomains();
    },
    refreshConfigStatus: true,
  });
}

onMounted(() => {
  void refreshAll();
});
</script>
