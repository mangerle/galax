<template>
  <div>
    <PageHeader title="证书管理">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">创建证书</a-button>
        <RefreshButton :loading="loading" @click="fetchCerts" />
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchCerts" />
    <!-- 证书列表展示 -->
    <a-table
      v-else
      :loading="loading"
      :dataSource="dataSource"
      :columns="columns"
      rowKey="id"
      size="middle"
      :scroll="{ x: 900 }"
      :pagination="{ defaultPageSize: 20, showSizeChanger: true, pageSizeOptions: ['10', '20', '50', '100'], hideOnSinglePage: true }"
      bordered
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'domains'">
          <span>{{ record.domains || '-' }}</span>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-popconfirm
              title="确定删除此证书吗？"
              ok-text="确认"
              cancel-text="取消"
              @confirm="handleDelete(record.id)"
            >
              <a-button type="link" size="small" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 创建/编辑证书 Drawer-->
    <AppDrawer
      ref="drawerRef"
      :title="drawerState.isEdit ? '编辑证书' : '创建证书'"
      :width="560"
      :open="drawerState.visible"
      :dirty="isDirty"
      :submitting="submitting"
      @close="closeDrawer"
    >
      <a-form :model="formState" ref="formRef" layout="vertical">
        <!-- 证书名称 -->
        <a-form-item
          name="name"
          label="证书名称"
          tooltip="由小写英文、数字、中划线和点号组成，且必须以小写英文或数字开头和结尾"
          :rules="[
            { required: true, message: '请输入证书名称' },
            { pattern: /^[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$/, message: '仅支持小写英文、数字、中划线和点号，且不能以中划线或点号开头/结尾' }
          ]"
        >
          <a-input v-model:value="formState.name" placeholder="请输入证书名称，如 console-ssl-cert" :disabled="drawerState.isEdit" />
        </a-form-item>

        <div v-if="drawerState.isEdit" style="margin-bottom: 16px; color: rgba(0,0,0,0.45)">
          注：出于信息安全考虑，不回显已保存的私钥内容。如果重新关联，请重新填写证书和私钥。
        </div>

        <!-- 证书内容 (PEM 格式) -->
        <a-form-item
          name="cert"
          label="证书内容 (Public Key / Certificate PEM)"
          :rules="[{ required: true, message: '请输入公钥证书内容' }]"
        >
          <a-textarea
            v-model:value="formState.cert"
            :rows="6"
            placeholder="-----BEGIN CERTIFICATE-----&#10;请输入您的 PEM 编码证书公钥内容...&#10;-----END CERTIFICATE-----"
          />
        </a-form-item>

        <!-- 私钥内容 (PEM 格式) -->
        <a-form-item
          name="key"
          label="私钥内容 (Private Key PEM)"
          :rules="[{ validator: validateKey }]"
        >
          <a-textarea
            v-model:value="formState.key"
            :rows="6"
            placeholder="-----BEGIN PRIVATE KEY-----&#10;请输入您的 PEM 编码证书私钥内容...&#10;-----END PRIVATE KEY-----"
          />
        </a-form-item>
      </a-form>
      <template #extra>
        <a-space>
          <a-button :disabled="submitting" @click="requestClose">取消</a-button>
          <a-button type="primary" :loading="submitting" @click="handleDrawerSubmit">确认</a-button>
        </a-space>
      </template>
    </AppDrawer>
  </div>
</template>

<script lang="ts" setup>
import { onMounted, reactive, ref } from 'vue';
import AppDrawer from '../../components/AppDrawer.vue';
import { useFormDirty } from '../../composables/useFormDirty';
import { message } from 'ant-design-vue';
import { certificateApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { CertificateSummary } from '../../types/console';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import LoadFailure from '../../components/LoadFailure.vue';

type CertificateRow = Omit<CertificateSummary, 'domains'> & { domains: string };

const loading = ref(false);
const loadError = ref('');
const submitting = ref(false);
const dataSource = ref<CertificateRow[]>([]);

const columns = [
  { title: '证书名称', dataIndex: 'id', key: 'id', width: 180 },
  { title: '关联域名', dataIndex: 'domains', key: 'domains' },
  { title: '有效期开始', dataIndex: 'validityStart', key: 'validityStart', width: 180 },
  { title: '有效期结束', dataIndex: 'validityEnd', key: 'validityEnd', width: 180 },
  { title: '操作', key: 'action', width: 120, fixed: 'right' }
];

const drawerState = reactive({
  visible: false,
  isEdit: false,
  editName: ''
});

const formRef = ref();
const formState = reactive({
  name: '',
  cert: '',
  key: ''
});
const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const { isDirty, resetBaseline } = useFormDirty(() => formState);
const requestClose = () => {
  drawerRef.value?.requestClose();
};

// 私钥校验:编辑模式私钥不回显,留空表示保持不变(后端保留原值)。
// 模板内联函数不支持 TS 类型注解与 Promise 全局解析(vue-tsc 报错),定义在 script 中。
const validateKey = (_: any, value: any): Promise<void> => {
  if (drawerState.isEdit && !value) {
    return Promise.resolve();
  }
  if (!value) {
    return Promise.reject('请输入证书私钥内容');
  }
  return Promise.resolve();
};

const fetchCerts = async () => {
  loading.value = true;
  loadError.value = '';
  try {
    const res = (await certificateApi.list()) || [];
    dataSource.value = res.map((c) => ({
      ...c,
      domains: Array.isArray(c.domains) ? c.domains.join(', ') : String(c.domains || ''),
      validityStart: c.validityStart || '',
      validityEnd: c.validityEnd || ''
    }));
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载证书列表失败');
  } finally {
    loading.value = false;
  }
};

const showCreateDrawer = () => {
  drawerState.visible = true;
  drawerState.isEdit = false;
  formState.name = '';
  formState.cert = '';
  formState.key = '';
  resetBaseline();
};

const showEditDrawer = (record: any) => {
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

const handleDelete = async (name: string) => {
  try {
    await certificateApi.remove(name);
    message.success('删除证书成功');
    fetchCerts();
  } catch (error) {
    message.error(getErrorMessage(error, '删除证书失败'));
  }
};

const handleDrawerSubmit = async () => {
  try {
    await formRef.value.validate();
  } catch {
    return;
  }

  const payload = {
    id: formState.name,
    cert: formState.cert,
    key: formState.key
  };

  submitting.value = true;
  try {
    if (drawerState.isEdit) {
      await certificateApi.update(drawerState.editName, payload);
    } else {
      await certificateApi.create(payload);
    }

    message.success(drawerState.isEdit ? '修改证书配置成功' : '证书关联成功');
    closeDrawer();
    fetchCerts();
  } catch (err) {
    message.error(getErrorMessage(err, '保存证书失败'));
  } finally {
    submitting.value = false;
  }
};

onMounted(() => {
  fetchCerts();
});
</script>
