<template>
  <div>
    <PageHeader title="域名管理">
      <template #extra>
        <ActionIconButton
          type="primary"
          :icon="PlusOutlined"
          tooltip="创建域名"
          @click="showCreateDrawer"
        />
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

    <LoadFailure v-if="loadError" :message="loadError" @retry="refreshAll" />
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
        rowKey="host"
        size="middle"
        table-layout="fixed"
        :pagination="pagination"
        bordered
      >
      <template #emptyText>
        <TableEmptyState
          :title="emptyTitle"
          :description="emptyDescription"
          :action-text="activeFilters.length > 0 ? '重置筛选' : '创建域名'"
          @action="handleEmptyAction"
        />
      </template>

      <template #bodyCell="{ column, record, index }">
        <template v-if="column.key === 'seq'">
          <span class="numeric-text">{{ resolveRowNumber(pagination, index) }}</span>
        </template>
        <template v-else-if="column.key === 'host'">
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
    </template>

    <AppDrawer
      :title="drawerState.isEdit ? '编辑域名' : '创建域名'"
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
          label="域名"
          tooltip="支持通配符，如 *.galax.com"
          :rules="[
            { required: true, message: '请输入域名' },
            { pattern: /^(\*\.)?(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z0-9][a-z0-9-]{0,61}[a-z0-9]$/, message: '请输入合法的域名格式' }
          ]"
        >
          <a-input
            v-model:value="formState.name"
            placeholder="请输入域名，例如: console.galax.com"
            :disabled="drawerState.isEdit"
          />
        </a-form-item>

        <a-form-item
          name="protocol"
          label="协议类型"
          :rules="[{ required: true, message: '请选择协议' }]"
        >
          <a-select
            v-model:value="formState.protocol"
            placeholder="请选择协议类型"
            @change="handleProtocolChange"
          >
            <a-select-option value="http">HTTP</a-select-option>
            <a-select-option value="https">HTTPS</a-select-option>
          </a-select>
        </a-form-item>

        <template v-if="formState.protocol === 'https'">
          <a-form-item
            name="certIdentifier"
            label="关联证书"
            :rules="[{ validator: validateCertIdentifier }]"
          >
            <a-select v-model:value="formState.certIdentifier" placeholder="请选择要绑定的 SSL 证书">
              <a-select-option
                v-for="cert in certificateOptions"
                :key="cert.value"
                :value="cert.value"
              >
                {{ cert.label }}
              </a-select-option>
            </a-select>
          </a-form-item>

          <a-form-item name="mustHttps">
            <a-checkbox v-model:checked="formState.mustHttps">
              强制 HTTPS 跳转
              <span class="form-hint">开启后，访问 HTTP 将被强制重定向至 HTTPS</span>
            </a-checkbox>
          </a-form-item>
        </template>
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
import { useSyncedListFilter } from '../../composables/useSyncedListFilter';
import { readQueryOptionalString, readQueryString } from '../../utils/queryParams';
import { TABLE_SEQ_COLUMN, resolveRowNumber } from '../../utils/tableOptions';
import { certificateApi, domainApi } from '../../api/console';
import type { DomainConfig } from '../../types/console';
import ActionIconButton from '../../components/ActionIconButton.vue';
import PageHeader from '../../components/PageHeader.vue';
import CopyButton from '../../components/CopyButton.vue';
import FilterBar from '../../components/FilterBar.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import StatusTag from '../../components/StatusTag.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';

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
const certificateOptions = ref<{ label: string; value: string }[]>([]);

const HTTPS_MODE_TEXT: Record<string, string> = {
  'off': 'HTTP',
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
  { ...TABLE_SEQ_COLUMN },
  { title: '域名', dataIndex: 'host', key: 'host', width: '27%', ellipsis: true },
  { title: 'HTTPS 模式', key: 'https_mode', width: '14%' },
  { title: '证书状态', key: 'certStatus', width: '13%' },
  { title: '关联证书', key: 'certName', width: '27%', ellipsis: true },
  { title: '操作', key: 'action', width: '13%' },
];

const drawerState = reactive({
  visible: false,
  isEdit: false,
  editName: '',
});

const formRef = ref();
const formState = reactive({
  name: '',
  protocol: 'http',
  certIdentifier: undefined as string | undefined,
  mustHttps: false,
});
const { isDirty, resetBaseline } = useFormDirty(() => formState);

// 模板校验器不接受内联类型注解与 Promise 泛型，统一在脚本中定义
function validateCertIdentifier(_rule: unknown, value?: string): Promise<void> {
  if (formState.protocol === 'https' && certificateOptions.value.length === 0 && !value) {
    // 当前角色看不到证书列表(证书管理为 admin 功能)且未绑定证书:无法选择
    return Promise.reject(new Error('证书列表为空，请由管理员先在「证书管理」中配置证书'));
  }
  if (formState.protocol === 'https' && !value) {
    return Promise.reject(new Error('请选择关联证书'));
  }
  return Promise.resolve();
}

async function loadCertificateNames(): Promise<void> {
  try {
    // 使用轻量证书名称接口(不含 PEM 与私钥),所有已认证用户均可安全拉取供 HTTPS 绑定
    const certNames = (await certificateApi.listNames()) || [];
    certificateOptions.value = certNames.map((id) => ({ label: id, value: id }));
  } catch {
    certificateOptions.value = [];
  }
}

async function refreshAll(): Promise<void> {
  await Promise.all([fetchDomains(), loadCertificateNames()]);
}

const handleProtocolChange = (val: string) => {
  if (val === 'https' && certificateOptions.value.length > 0) {
    formState.certIdentifier = certificateOptions.value[0].value;
  } else {
    formState.certIdentifier = undefined;
  }
};

const showCreateDrawer = () => {
  drawerState.visible = true;
  drawerState.isEdit = false;
  drawerState.editName = '';
  formState.name = '';
  formState.protocol = 'http';
  formState.certIdentifier = undefined;
  formState.mustHttps = false;
  resetBaseline();
};

const showEditDrawer = (record: DomainConfig) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.host;

  formState.name = record.host;
  formState.protocol = record.https_mode === 'off' ? 'http' : 'https';
  formState.certIdentifier = record.certificate_id || undefined;
  formState.mustHttps = record.https_mode === 'force';
  resetBaseline();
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

async function handleDrawerSubmit(): Promise<void> {
  try {
    await formRef.value.validate();
  } catch {
    message.warning('请检查表单中标红项，修正后再提交');
    return;
  }

  const httpsMode =
    formState.protocol === 'http' ? 'off' : formState.mustHttps ? 'force' : 'on';

  const payload: DomainConfig = {
    host: formState.name,
    https_mode: httpsMode,
    certificate_id: httpsMode === 'off' ? null : formState.certIdentifier || null,
  };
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
