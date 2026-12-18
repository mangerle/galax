<template>
  <div>
    <PageHeader title="证书管理">
      <template #extra>
        <ActionIconButton
          type="primary"
          :icon="PlusOutlined"
          tooltip="创建证书"
          @click="showCreateDrawer"
        />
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

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchCerts" />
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
        :pagination="pagination"
        bordered
      >
      <template #emptyText>
        <TableEmptyState
          :title="emptyTitle"
          :description="emptyDescription"
          :action-text="activeFilters.length > 0 ? '重置筛选' : '创建证书'"
          @action="handleEmptyAction"
        />
      </template>

      <template #bodyCell="{ column, record, index }">
        <template v-if="column.key === 'seq'">
          <span class="numeric-text">{{ resolveRowNumber(pagination, index) }}</span>
        </template>
        <template v-else-if="column.key === 'id'">
          <div class="cell-inline">
            <button
              type="button"
              class="cell-link mono-text"
              :title="record.id"
              @click="openDetail(record as CertificateSummary)"
            >
              {{ record.id }}
            </button>
            <CopyButton :text="record.id" icon-only label="复制证书 ID" />
          </div>
        </template>
        <template v-else-if="column.key === 'domains'">
          <EllipsisText :text="record.domains.join(', ')" mono fallback="-" />
        </template>
        <template v-else-if="column.key === 'validityStart'">
          <EllipsisText :text="certificateValidity(record).startText" mono />
        </template>
        <template v-else-if="column.key === 'validityEnd'">
          <EllipsisText :text="certificateValidity(record).endText" mono />
        </template>
        <template v-else-if="column.key === 'status'">
          <StatusTag
            :tone="certificateValidity(record).tone"
            :dot="certificateValidity(record).tone !== 'neutral'"
            truncate
            :title="certificateValidity(record).statusText"
          >
            {{ certificateValidity(record).statusText }}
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
    </template>

    <AppDrawer
      :open="detailOpen"
      :title="detailTitle"
      size="lg"
      @close="closeDetail"
    >
      <CertificateDetailPanel v-if="detailRecord" :record="detailRecord" />
    </AppDrawer>

    <AppDrawer
      :title="drawerState.isEdit ? '编辑证书' : '创建证书'"
      size="md"
      :open="drawerState.visible"
      :dirty="isDirty"
      :submitting="submitting"
      :submit-text="drawerState.isEdit ? '保存' : '创建'"
      @close="closeDrawer"
      @submit="handleDrawerSubmit"
    >
      <a-form ref="formRef" :model="formState" layout="vertical" scroll-to-first-error>
        <a-form-item
          name="name"
          label="证书名称"
          tooltip="由小写英文、数字、中划线和点号组成，且必须以小写英文或数字开头和结尾"
          :rules="[
            { required: true, message: '请输入证书名称' },
            { pattern: /^[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$/, message: '仅支持小写英文、数字、中划线和点号，且不能以中划线或点号开头/结尾' }
          ]"
        >
          <a-input
            v-model:value="formState.name"
            placeholder="请输入证书名称，如 console-ssl-cert"
            :disabled="drawerState.isEdit"
          />
        </a-form-item>

        <a-alert
          v-if="drawerState.isEdit"
          type="info"
          show-icon
          class="cert-note"
          message="出于信息安全考虑，不回显已保存的私钥内容；如需重新关联，请重新填写证书和私钥。"
        />

        <a-form-item
          name="cert"
          label="证书内容 (Public Key / Certificate PEM)"
          :rules="[{ required: true, message: '请输入公钥证书内容' }]"
        >
          <a-textarea
            v-model:value="formState.cert"
            class="pem-textarea"
            :rows="6"
            placeholder="-----BEGIN CERTIFICATE-----&#10;请输入您的 PEM 编码证书公钥内容...&#10;-----END CERTIFICATE-----"
          />
        </a-form-item>

        <a-form-item
          name="key"
          label="私钥内容 (Private Key PEM)"
          :rules="[{ validator: validateKey }]"
        >
          <a-textarea
            v-model:value="formState.key"
            class="pem-textarea"
            :rows="6"
            placeholder="-----BEGIN PRIVATE KEY-----&#10;请输入您的 PEM 编码证书私钥内容...&#10;-----END PRIVATE KEY-----"
          />
        </a-form-item>
      </a-form>
    </AppDrawer>
  </div>
</template>

<script lang="ts" setup>
import { PlusOutlined } from '@ant-design/icons-vue';
import { message } from 'ant-design-vue';
import { computed, onMounted, reactive, ref } from 'vue';
import AppDrawer from '../../components/AppDrawer.vue';
import { useFormDirty } from '../../composables/useFormDirty';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import { useDetailDrawer } from '../../composables/useDetailDrawer';
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { readQueryString } from '../../utils/queryParams';
import {
  summarizeCertificateValidity,
  type CertificateValiditySummary,
} from '../../utils/certificateValidity';
import { TABLE_SEQ_COLUMN, resolveRowNumber } from '../../utils/tableOptions';
import { certificateApi } from '../../api/console';
import type { CertificateSummary } from '../../types/console';
import CertificateDetailPanel from './components/CertificateDetailPanel.vue';
import ActionIconButton from '../../components/ActionIconButton.vue';
import PageHeader from '../../components/PageHeader.vue';
import CopyButton from '../../components/CopyButton.vue';
import FilterBar from '../../components/FilterBar.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';

interface CertificateListFilter {
  name: string;
  domain: string;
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

const filteredDataSource = computed(() => {
  const filter = appliedFilter.value;
  const name = filter.name.trim().toLowerCase();
  const domain = filter.domain.trim().toLowerCase();
  return dataSource.value.filter((record) => {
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
  { ...TABLE_SEQ_COLUMN },
  { title: '证书名称', dataIndex: 'id', key: 'id', width: '15%', ellipsis: true },
  { title: '关联域名', key: 'domains', width: '19%', ellipsis: true },
  { title: '有效期开始', key: 'validityStart', width: '17%', ellipsis: true },
  { title: '有效期结束', key: 'validityEnd', width: '17%', ellipsis: true },
  { title: '状态', key: 'status', width: '13%' },
  { title: '操作', key: 'action', width: '13%' },
];

const { detailOpen, detailRecord, openDetail, closeDetail } =
  useDetailDrawer<CertificateSummary>();
const detailTitle = computed(() =>
  detailRecord.value ? `证书详情：${detailRecord.value.id}` : '证书详情'
);

function certificateValidity(record: CertificateSummary): CertificateValiditySummary {
  return summarizeCertificateValidity(record.validityStart, record.validityEnd);
}

const drawerState = reactive({
  visible: false,
  isEdit: false,
  editName: '',
});

const formRef = ref();
const formState = reactive({
  name: '',
  cert: '',
  key: '',
});
const { isDirty, resetBaseline } = useFormDirty(() => formState);

// 私钥校验:编辑模式私钥不回显,留空表示保持不变(后端保留原值)。
// 模板内联函数不支持 TS 类型注解与 Promise 全局解析(vue-tsc 报错),定义在脚本中。
function validateKey(_rule: unknown, value?: string): Promise<void> {
  if (drawerState.isEdit && !value) {
    return Promise.resolve();
  }
  if (!value) {
    return Promise.reject(new Error('请输入证书私钥内容'));
  }
  return Promise.resolve();
}

const showCreateDrawer = () => {
  drawerState.visible = true;
  drawerState.isEdit = false;
  drawerState.editName = '';
  formState.name = '';
  formState.cert = '';
  formState.key = '';
  resetBaseline();
};

const showEditDrawer = (record: CertificateSummary) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.id;
  formState.name = record.id;
  // 编辑时 key 保持为空:列表接口不回显私钥,空 key 提交由后端保留原值。
  // 不再用 Mock PEM 兜底——保存 Mock 数据会把网关 TLS 污染成假证书。
  formState.cert = record.cert || '';
  formState.key = '';
  resetBaseline();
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

async function handleDrawerSubmit(): Promise<void> {
  try {
    await formRef.value.validate();
  } catch {
    message.warning('请检查表单中标红项，修正后再提交');
    return;
  }

  const payload = {
    id: formState.name,
    cert: formState.cert,
    key: formState.key,
  };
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

<style scoped>
.cert-note {
  margin-bottom: var(--space-4);
}

.pem-textarea {
  font-family: var(--font-mono);
  font-size: var(--font-size-xs);
}
</style>
