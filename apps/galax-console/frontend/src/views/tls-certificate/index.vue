<template>
  <div>
    <PageHeader title="证书管理">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">创建证书</a-button>
        <RefreshButton :loading="loading" @click="fetchCerts" />
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchCerts" />
    <TableSkeleton
      v-else-if="loading && dataSource.length === 0"
      :columns="columns.length"
      :rows="5"
    />
    <template v-else>
      <ListSummaryBar :count="dataSource.length" />
      <a-table
        :loading="loading"
        :dataSource="dataSource"
        :columns="columns"
        rowKey="id"
        size="middle"
        :scroll="{ x: 980 }"
        :pagination="pagination"
        bordered
      >
      <template #emptyText>
        <TableEmptyState
          title="暂无 TLS 证书"
          description="创建证书并填写 PEM 公钥与私钥后，可在域名管理中绑定使用。"
          action-text="创建证书"
          @action="showCreateDrawer"
        />
      </template>

      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'id'">
          <div class="copy-cell">
            <EllipsisText :text="record.id" mono />
            <CopyButton :text="record.id" icon-only label="复制证书 ID" />
          </div>
        </template>
        <template v-else-if="column.key === 'domains'">
          <EllipsisText :text="record.domains" />
        </template>
        <template v-else-if="column.key === 'validityStart' || column.key === 'validityEnd'">
          <span class="numeric-text">{{ record[column.key] || '-' }}</span>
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
import { message } from 'ant-design-vue';
import { onMounted, reactive, ref } from 'vue';
import AppDrawer from '../../components/AppDrawer.vue';
import { useFormDirty } from '../../composables/useFormDirty';
import { useMutationFeedback } from '../../composables/useMutationFeedback';
import { useResourceList } from '../../composables/useResourceList';
import { useTablePaginationQuery } from '../../composables/useTablePaginationQuery';
import { certificateApi } from '../../api/console';
import type { CertificateSummary } from '../../types/console';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import CopyButton from '../../components/CopyButton.vue';
import EllipsisText from '../../components/EllipsisText.vue';
import ListSummaryBar from '../../components/ListSummaryBar.vue';
import LoadFailure from '../../components/LoadFailure.vue';
import TableEmptyState from '../../components/TableEmptyState.vue';
import TableSkeleton from '../../components/TableSkeleton.vue';

type CertificateRow = Omit<CertificateSummary, 'domains'> & { domains: string };

const { pagination } = useTablePaginationQuery();

const {
  loading,
  loadError,
  items: dataSource,
  load: fetchCerts,
} = useResourceList<CertificateRow>({
  fetchList: async () => {
    const list = (await certificateApi.list()) || [];
    return list.map((cert) => ({
      ...cert,
      domains: Array.isArray(cert.domains) ? cert.domains.join(', ') : String(cert.domains || ''),
      validityStart: cert.validityStart || '',
      validityEnd: cert.validityEnd || '',
    }));
  },
  errorMessage: '加载证书列表失败',
});

const { submitting, runAction } = useMutationFeedback();

const columns = [
  { title: '证书名称', dataIndex: 'id', key: 'id', width: 220, ellipsis: true },
  { title: '关联域名', dataIndex: 'domains', key: 'domains' },
  { title: '有效期开始', dataIndex: 'validityStart', key: 'validityStart', width: 180 },
  { title: '有效期结束', dataIndex: 'validityEnd', key: 'validityEnd', width: 180 },
  { title: '操作', key: 'action', width: 120, fixed: 'right' },
];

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

const showEditDrawer = (record: CertificateRow) => {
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
