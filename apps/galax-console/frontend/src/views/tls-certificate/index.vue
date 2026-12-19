<template>
  <div>
    <PageHeader title="证书管理" description="集中管理 TLS 公钥证书与私钥，实时追踪证书有效期状态">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">
          <template #icon><PlusOutlined /></template>
          添加证书
        </a-button>
      </template>
    </PageHeader>

    <FilterBar
      :show-search="false"
      :refresh-loading="loading"
      @reset="handleReset"
      @refresh="fetchCerts"
    >
      <a-form :model="filterState" layout="inline" @submit.prevent="applyFilter">
        <a-form-item label="证书名称">
          <a-input
            v-model:value="filterState.name"
            placeholder="搜索证书名称"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
        <a-form-item label="关联域名">
          <a-input
            v-model:value="filterState.domain"
            placeholder="搜索关联域名"
            allow-clear
            @change="scheduleApply"
            @pressEnter="applyFilter"
          />
        </a-form-item>
      </a-form>
    </FilterBar>

    <ResourceListShell
      :loading="loading"
      :load-error="loadError"
      :raw-count="dataSource.length"
      :count="filteredRows.length"
      unit="张证书"
      :filters="activeFilters"
      :skeleton-columns="columns.length"
      :skeleton-rows="5"
      @retry="fetchCerts"
      @remove-filter="handleRemoveFilter"
      @clear-filters="handleReset"
    >
      <a-table
        :loading="loading"
        :dataSource="filteredRows"
        :columns="columns"
        rowKey="id"
        size="middle"
        table-layout="fixed"
        :pagination="pagination"
      >
        <template #emptyText>
          <TableEmptyState
            :title="emptyTitle"
            :description="emptyDescription"
            :action-text="activeFilters.length > 0 ? '重置筛选' : '创建证书'"
            @action="handleEmptyAction"
          />
        </template>

        <template #bodyCell="{ column, record }">
          <template v-if="column.key === 'id'">
            <div class="cell-inline">
              <button
                type="button"
                class="cell-link mono-text"
                :title="record.id"
                @click="openDetail(record)"
              >
                {{ record.id }}
              </button>
              <CopyButton :text="record.id" icon-only label="复制证书 ID" />
            </div>
          </template>
          <template v-else-if="column.key === 'domains'">
            <EllipsisText :text="record.domainsText" mono fallback="-" />
          </template>
          <template v-else-if="column.key === 'validityStart'">
            <EllipsisText :text="record.validity.startText" mono />
          </template>
          <template v-else-if="column.key === 'validityEnd'">
            <EllipsisText :text="record.validity.endText" mono />
          </template>
          <template v-else-if="column.key === 'status'">
            <StatusTag
              :tone="record.validity.tone"
              :dot="record.validity.tone !== 'neutral'"
              truncate
              :title="record.validity.statusText"
            >
              {{ record.validity.statusText }}
            </StatusTag>
          </template>
          <template v-else-if="column.key === 'action'">
            <a-space size="small">
              <a-button type="link" size="small" class="action-link" @click="showEditDrawer(record)">
                编辑
              </a-button>
              <a-popconfirm
                title="确定删除该证书吗？"
                ok-text="删除"
                cancel-text="取消"
                @confirm="handleDelete(record.id)"
              >
                <a-button type="link" size="small" class="action-link" danger>删除</a-button>
              </a-popconfirm>
            </a-space>
          </template>
        </template>
      </a-table>
    </ResourceListShell>

    <AppDrawer
      :open="detailOpen"
      :title="detailTitle"
      size="lg"
      @close="closeDetail"
    >
      <CertificateDetailPanel v-if="detailRecord" :record="detailRecord" />
    </AppDrawer>

    <CertificateFormDrawer
      :open="drawerState.visible"
      :is-edit="drawerState.isEdit"
      :record="drawerState.record"
      :submitting="submitting"
      @close="closeDrawer"
      @submit="handleDrawerSubmit"
    />
  </div>
</template>

<script lang="ts" setup>
import { PlusOutlined } from '@ant-design/icons-vue';
import { computed, onMounted, reactive } from 'vue';
import AppDrawer from '../../components/AppDrawer.vue';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import { useDetailDrawer } from '../../composables/useDetailDrawer';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { readQueryString } from '../../utils/queryParams';
import {
  summarizeCertificateValidity,
  type CertificateValiditySummary,
} from '../../utils/certificateValidity';
import { certificateApi } from '../../api/console';
import type { CertificateSummary } from '../../types/console';
import CertificateDetailPanel from './components/CertificateDetailPanel.vue';
import CertificateFormDrawer, {
  type CertificateFormPayload,
} from './components/CertificateFormDrawer.vue';
import PageHeader from '../../components/PageHeader.vue';
import CopyButton from '../../components/CopyButton.vue';
import FilterBar from '../../components/FilterBar.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ResourceListShell from '../../components/ResourceListShell.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';

interface CertificateListFilter {
  name: string;
  domain: string;
}

/** 预计算行视图：前置计算证书有效期摘要与域名拼接文本，避免模板多列重复解析日期。 */
interface CertificateRow extends CertificateSummary {
  domainsText: string;
  validity: CertificateValiditySummary;
}

const {
  draft: filterState,
  applied: appliedFilter,
  apply: applyFilter,
  scheduleApply,
  reset: handleReset,
  patchApplied,
  pagination,
} = useSyncedListFilter<CertificateListFilter>({
  initial: { name: '', domain: '' },
  codec: {
    decode: (query) => ({
      name: readQueryString(query, 'name'),
      domain: readQueryString(query, 'domain'),
    }),
    encode: (filter) => ({ name: filter.name, domain: filter.domain }),
    keys: ['name', 'domain'],
  },
});

const {
  loading,
  loadError,
  items: dataSource,
  load: fetchCerts,
} = useResourceList<CertificateSummary>({
  fetchList: async () => {
    const list = (await certificateApi.list()) || [];
    return list.map((cert) => ({
      ...cert,
      domains: Array.isArray(cert.domains) ? cert.domains : [],
      validityStart: cert.validityStart || '',
      validityEnd: cert.validityEnd || '',
    }));
  },
  errorMessage: '加载证书列表失败',
});

const { submitting, runAction } = useMutationFeedback();

const preparedRows = computed<CertificateRow[]>(() =>
  dataSource.value.map((record) => ({
    ...record,
    domainsText: record.domains.join(', '),
    validity: summarizeCertificateValidity(record.validityStart, record.validityEnd),
  }))
);

const filteredRows = computed<CertificateRow[]>(() => {
  const filter = appliedFilter.value;
  const name = filter.name.trim().toLowerCase();
  const domain = filter.domain.trim().toLowerCase();
  return preparedRows.value.filter((record) => {
    if (name && !record.id.toLowerCase().includes(name)) {
      return false;
    }
    if (domain && !record.domains.some((item) => item.toLowerCase().includes(domain))) {
      return false;
    }
    return true;
  });
});

const activeFilters = computed(() => {
  const filter = appliedFilter.value;
  const list: Array<{ id: string; label: string; value: string }> = [];
  if (filter.name.trim()) {
    list.push({ id: 'name', label: '证书名称', value: filter.name.trim() });
  }
  if (filter.domain.trim()) {
    list.push({ id: 'domain', label: '关联域名', value: filter.domain.trim() });
  }
  return list;
});

const emptyTitle = computed(() =>
  dataSource.value.length === 0 ? '暂无 TLS 证书' : '没有匹配的证书'
);

const emptyDescription = computed(() =>
  dataSource.value.length === 0
    ? '创建证书并填写 PEM 公钥与私钥后，可在域名管理中绑定使用。'
    : '调整筛选条件后重试。'
);

function handleRemoveFilter(id: string): void {
  if (id === 'name') {
    patchApplied({ name: '' });
  } else if (id === 'domain') {
    patchApplied({ domain: '' });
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
  { title: '证书名称', dataIndex: 'id', key: 'id', width: '17%', ellipsis: true },
  { title: '关联域名', key: 'domains', width: '21%', ellipsis: true },
  { title: '有效期开始', key: 'validityStart', width: '18%', ellipsis: true },
  { title: '有效期结束', key: 'validityEnd', width: '18%', ellipsis: true },
  { title: '状态', key: 'status', width: '14%' },
  { title: '操作', key: 'action', width: '12%' },
];

const { detailOpen, detailRecord, openDetail, closeDetail } =
  useDetailDrawer<CertificateSummary>();
const detailTitle = computed(() =>
  detailRecord.value ? `证书详情：${detailRecord.value.id}` : '证书详情'
);

const drawerState = reactive<{
  visible: boolean;
  isEdit: boolean;
  editName: string;
  record: CertificateSummary | null;
}>({
  visible: false,
  isEdit: false,
  editName: '',
  record: null,
});

const showCreateDrawer = () => {
  drawerState.visible = true;
  drawerState.isEdit = false;
  drawerState.editName = '';
  drawerState.record = null;
};

const showEditDrawer = (record: CertificateSummary) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.id;
  drawerState.record = record;
};

const closeDrawer = () => {
  drawerState.visible = false;
};

async function handleDelete(name: string): Promise<void> {
  await runAction({
    action: () => certificateApi.remove(name),
    successMessage: '删除证书成功',
    errorMessage: '删除证书失败',
    onSuccess: fetchCerts,
    refreshConfigStatus: true,
  });
}

async function handleDrawerSubmit(payload: CertificateFormPayload): Promise<void> {
  const editing = drawerState.isEdit;
  await runAction({
    action: () =>
      editing
        ? certificateApi.update(drawerState.editName, payload)
        : certificateApi.create(payload),
    successMessage: editing ? '修改证书配置成功' : '证书关联成功',
    errorMessage: '保存证书失败',
    onSuccess: async () => {
      closeDrawer();
      await fetchCerts();
    },
    refreshConfigStatus: true,
  });
}

onMounted(() => {
  void fetchCerts();
});
</script>
