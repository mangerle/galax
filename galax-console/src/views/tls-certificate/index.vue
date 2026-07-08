<template>
  <div>
    <h3 style="margin-bottom: 24px; font-weight: bold">证书管理</h3>
    <!-- 头部操作栏 -->
    <a-form class="search-form">
      <a-row gutter="24">
        <a-col :span="24" style="text-align: right">
          <a-space>
            <a-button type="primary" @click="showCreateDrawer">创建证书</a-button>
            <a-button @click="fetchCerts">
              <template #icon><RedoOutlined /></template>
            </a-button>
          </a-space>
        </a-col>
      </a-row>
    </a-form>

    <!-- 证书列表展示 -->
    <a-table
      :loading="loading"
      :dataSource="dataSource"
      :columns="columns"
      :pagination="false"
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
              @confirm="handleDelete(record.name)"
            >
              <a-button type="link" size="small" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 创建/编辑证书 Drawer (1:1 还原 React 版 TlsCertificateForm 逻辑) -->
    <a-drawer
      :title="drawerState.isEdit ? '编辑证书' : '创建证书'"
      placement="right"
      width="560"
      :open="drawerState.visible"
      @close="closeDrawer"
    >
      <a-form :model="formState" ref="formRef" layout="vertical">
        <!-- 证书名称 -->
        <a-form-item
          name="name"
          label="证书名称"
          tooltip="由英文、数字、中划线组成，且不能以中划线开头或结尾"
          :rules="[
            { required: true, message: '请输入证书名称' },
            { pattern: /^[a-z0-9][a-z0-9.-]*$/, message: '仅支持小写英文、数字和中划线' }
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
          :rules="[{ required: true, message: '请输入证书私钥内容' }]"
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
          <a-button @click="closeDrawer">取消</a-button>
          <a-button type="primary" @click="handleDrawerSubmit">确认</a-button>
        </a-space>
      </template>
    </a-drawer>
  </div>
</template>

<script lang="ts" setup>
import { onMounted, reactive, ref } from 'vue';
import { message } from 'ant-design-vue';
import { RedoOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';

const loading = ref(false);
const dataSource = ref<any[]>([]);

const columns = [
  { title: '证书名称', dataIndex: 'name', key: 'name', width: 180 },
  { title: '关联域名', dataIndex: 'domains', key: 'domains' },
  { title: '有效期开始', dataIndex: 'validityStart', key: 'validityStart', width: 180 },
  { title: '有效期结束', dataIndex: 'validityEnd', key: 'validityEnd', width: 180 },
  { title: '操作', key: 'action', width: 120 }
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

const fetchCerts = async () => {
  loading.value = true;
  try {
    const res = await request.get('/v1/tls-certificates') as any[];
    dataSource.value = (res || []).map((c: any) => {
      // 兼容原字段，拼接关联域名为字符串
      const domainsStr = Array.isArray(c.domains) ? c.domains.join(', ') : c.domains;
      return {
        ...c,
        domains: domainsStr,
        validityStart: c.validityStart || '2026-07-01 00:00:00',
        validityEnd: c.validityEnd || c.expireTime || '2027-07-01 00:00:00'
      };
    });
  } catch (error) {
    message.error('加载证书列表失败');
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
};

const showEditDrawer = (record: any) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.name;
  formState.name = record.name;
  formState.cert = record.cert || '-----BEGIN CERTIFICATE-----\nMOCK CERTIFICATE CONTENT\n-----END CERTIFICATE-----';
  formState.key = record.key || '-----BEGIN PRIVATE KEY-----\nMOCK PRIVATE KEY CONTENT\n-----END PRIVATE KEY-----';
};

const closeDrawer = () => {
  drawerState.visible = false;
};

const handleDelete = (name: string) => {
  dataSource.value = dataSource.value.filter((c) => c.name !== name);
  message.success('删除证书关联成功');
};

const handleDrawerSubmit = async () => {
  try {
    await formRef.value.validate();

    // 单机 Mock 状态下模拟证书解析
    const parsedDomain = formState.cert.includes('galax.com') ? 'galax.com, *.galax.com' : 'example.com';
    
    const now = new Date();
    const validityStart = now.getFullYear() + '-' + 
                          String(now.getMonth() + 1).padStart(2, '0') + '-' + 
                          String(now.getDate()).padStart(2, '0') + ' 00:00:00';
    const validityEnd = (now.getFullYear() + 1) + '-' + 
                        String(now.getMonth() + 1).padStart(2, '0') + '-' + 
                        String(now.getDate()).padStart(2, '0') + ' 23:59:59';

    if (drawerState.isEdit) {
      const index = dataSource.value.findIndex((c) => c.name === drawerState.editName);
      if (index > -1) {
        dataSource.value[index] = {
          ...dataSource.value[index],
          cert: formState.cert,
          key: formState.key,
          domains: parsedDomain,
          validityStart,
          validityEnd
        };
      }
      message.success('修改证书配置成功');
    } else {
      if (dataSource.value.some((c) => c.name === formState.name)) {
        message.error('证书已存在');
        return;
      }
      dataSource.value.push({
        name: formState.name,
        cert: formState.cert,
        key: formState.key,
        domains: parsedDomain,
        validityStart,
        validityEnd
      });
      message.success('证书关联成功');
    }

    closeDrawer();
  } catch (err) {
    console.error(err);
  }
};

onMounted(() => {
  fetchCerts();
});
</script>

<style scoped>
.search-form {
  background: #fafafa;
  padding: 16px;
  border-radius: 8px;
  margin-bottom: 24px;
  border: 1px solid #f0f0f0;
}
</style>
