<template>
  <div>
    <PageHeader title="域名管理">
      <template #extra>
        <a-button type="primary" @click="showCreateDrawer">创建域名</a-button>
        <RefreshButton :loading="loading" @click="fetchDomains" />
      </template>
    </PageHeader>

    <LoadFailure v-if="loadError" :message="loadError" @retry="fetchDomains" />
    <!-- 域名展示列表 -->
    <a-table
      v-else
      :loading="loading"
      :dataSource="dataSource"
      :columns="columns"
      rowKey="host"
      size="middle"
      :scroll="{ x: 820 }"
      :pagination="{ defaultPageSize: 20, showSizeChanger: true, pageSizeOptions: ['10', '20', '50', '100'], hideOnSinglePage: true }"
      bordered
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'https_mode'">
          <a-tag v-if="record.https_mode === 'force'" color="red">强制 HTTPS</a-tag>
          <a-tag v-else-if="record.https_mode === 'on'" color="green">HTTPS</a-tag>
          <a-tag v-else color="blue">HTTP</a-tag>
        </template>
        <template v-else-if="column.key === 'certStatus'">
          <span v-if="record.https_mode !== 'off'">
            <a-tag color="green">已绑定: {{ record.certificate_id || '默认证书' }}</a-tag>
          </span>
          <span v-else>
            <a-tag color="default">未绑定证书</a-tag>
          </span>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-popconfirm
              title="确定删除此域名吗？"
              ok-text="确认"
              cancel-text="取消"
              @confirm="handleDelete(record.host)"
            >
              <a-button type="link" size="small" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 创建/编辑域名抽屉-->
    <AppDrawer
      ref="drawerRef"
      :title="drawerState.isEdit ? '编辑域名' : '创建域名'"
      :width="560"
      :open="drawerState.visible"
      :dirty="isDirty"
      :submitting="submitting"
      @close="closeDrawer"
    >
      <a-form :model="formState" ref="formRef" layout="vertical">
        <!-- 域名名称 -->
        <a-form-item
          name="name"
          label="域名"
          tooltip="支持通配符，如 *.galax.com"
          :rules="[
            { required: true, message: '请输入域名' },
            { pattern: /^(\*\.)?(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z0-9][a-z0-9-]{0,61}[a-z0-9]$/, message: '请输入合法的域名格式' }
          ]"
        >
          <a-input v-model:value="formState.name" placeholder="请输入域名，例如: console.galax.com" :disabled="drawerState.isEdit" />
        </a-form-item>

        <!-- 协议选择 -->
        <a-form-item
          name="protocol"
          label="协议类型"
          :rules="[{ required: true, message: '请选择协议' }]"
        >
          <a-select v-model:value="formState.protocol" placeholder="请选择协议类型" @change="handleProtocolChange">
            <a-select-option value="http">HTTP</a-select-option>
            <a-select-option value="https">HTTPS</a-select-option>
          </a-select>
        </a-form-item>

        <!-- 证书选择 (当协议选择 HTTPS 时才展示，支持读取已有证书) -->
        <div v-if="formState.protocol === 'https'">
          <a-form-item
            name="certIdentifier"
            label="关联证书"
            :rules="[{ validator: validateCertIdentifier }]"
          >
            <a-select v-model:value="formState.certIdentifier" placeholder="请选择要绑定的 SSL 证书">
              <a-select-option v-for="cert in certificateOptions" :key="cert.value" :value="cert.value">
                {{ cert.label }}
              </a-select-option>
            </a-select>
          </a-form-item>

          <!-- 强制 HTTPS 复选框 -->
          <a-form-item name="mustHttps">
            <a-checkbox v-model:checked="formState.mustHttps">
              强制 HTTPS 跳转
              <span style="font-size: 12px; color: rgba(0,0,0,0.45); margin-left: 8px">(开启后，访问 HTTP 将被强制重定向至 HTTPS)</span>
            </a-checkbox>
          </a-form-item>
        </div>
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
import { certificateApi, domainApi } from '../../api/console';
import { getErrorMessage } from '../../utils/request';
import type { DomainConfig } from '../../types/console';
import PageHeader from '../../components/PageHeader.vue';
import RefreshButton from '../../components/RefreshButton.vue';
import LoadFailure from '../../components/LoadFailure.vue';

const loading = ref(false);
const loadError = ref('');
const submitting = ref(false);
const dataSource = ref<DomainConfig[]>([]);
const certificateOptions = ref<{ label: string; value: string }[]>([]);

// 证书必选校验:模板内联函数不支持 TS 类型注解与 Promise 全局解析(vue-tsc 报错),
// 定义在 script setup 中供模板引用。
const validateCertIdentifier = (_: any, value: any): Promise<void> => {
  if (formState.protocol === 'https' && certificateOptions.value.length === 0 && !value) {
    // 当前角色看不到证书列表(证书管理为 admin 功能)且未绑定证书:无法选择
    return Promise.reject('证书列表为空,请由管理员先在「证书管理」中配置证书');
  }
  if (formState.protocol === 'https' && !value) {
    return Promise.reject('请选择关联证书');
  }
  return Promise.resolve();
};

const columns = [
  { title: '域名', dataIndex: 'host', key: 'host', width: 240 },
  { title: '协议', key: 'https_mode', width: 160 },
  { title: '证书绑定状态', key: 'certStatus' },
  { title: '操作', key: 'action', width: 150, fixed: 'right' }
];

const drawerState = reactive({
  visible: false,
  isEdit: false,
  editName: ''
});

const formRef = ref();
const formState = reactive({
  name: '',
  protocol: 'http',
  certIdentifier: undefined as string | undefined,
  mustHttps: false
});
const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const { isDirty, resetBaseline } = useFormDirty(() => formState);
const requestClose = () => {
  drawerRef.value?.requestClose();
};

const fetchDomains = async () => {
  loading.value = true;
  loadError.value = '';
  try {
    dataSource.value = (await domainApi.list()) || [];

    // 使用轻量证书名称接口(不含 PEM 与私钥),所有已认证用户均可安全拉取供 HTTPS 绑定
    try {
      const certNames = (await certificateApi.listNames()) || [];
      certificateOptions.value = certNames.map((id) => ({
        label: id,
        value: id
      }));
    } catch {
      certificateOptions.value = [];
    }
  } catch (error) {
    loadError.value = getErrorMessage(error, '加载域名列表失败');
  } finally {
    loading.value = false;
  }
};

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
  formState.name = '';
  formState.protocol = 'http';
  formState.certIdentifier = undefined;
  formState.mustHttps = false;
  resetBaseline();
};

const showEditDrawer = (record: any) => {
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

const handleDelete = async (host: string) => {
  try {
    await domainApi.remove(host);
    message.success('删除域名成功');
    fetchDomains();
  } catch (error) {
    message.error(getErrorMessage(error, '删除域名失败'));
  }
};

const handleDrawerSubmit = async () => {
  try {
    await formRef.value.validate();
  } catch {
    return;
  }

  const httpsMode =
    formState.protocol === 'http'
      ? 'off'
      : formState.mustHttps
        ? 'force'
        : 'on';

  const payload: DomainConfig = {
    host: formState.name,
    https_mode: httpsMode,
    certificate_id: httpsMode === 'off' ? null : formState.certIdentifier || null
  };

  submitting.value = true;
  try {
    if (drawerState.isEdit) {
      await domainApi.update(drawerState.editName, payload);
    } else {
      await domainApi.create(payload);
    }

    message.success(drawerState.isEdit ? '更新域名配置成功' : '创建域名成功');
    closeDrawer();
    fetchDomains();
  } catch (err) {
    message.error(getErrorMessage(err, '保存域名失败'));
  } finally {
    submitting.value = false;
  }
};

onMounted(() => {
  fetchDomains();
});
</script>
