<template>
  <div>
    <h3 style="margin-bottom: 24px; font-weight: bold">域名管理</h3>
    <!-- 头部表单与按钮 (与 React 版一致) -->
    <a-form class="search-form">
      <a-row gutter="24">
        <a-col :span="24" style="text-align: right">
          <a-space>
            <a-button type="primary" @click="showCreateDrawer">创建域名</a-button>
            <a-button @click="fetchDomains">
              <template #icon><RedoOutlined /></template>
            </a-button>
          </a-space>
        </a-col>
      </a-row>
    </a-form>

    <!-- 域名展示列表 -->
    <a-table
      :loading="loading"
      :dataSource="dataSource"
      :columns="columns"
      :pagination="false"
      bordered
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'enableHttps'">
          <a-tag v-if="record.enableHttps === 'force'" color="red">强制 HTTPS</a-tag>
          <a-tag v-else-if="record.enableHttps === 'on'" color="green">HTTPS</a-tag>
          <a-tag v-else color="blue">HTTP</a-tag>
        </template>
        <template v-else-if="column.key === 'certStatus'">
          <span v-if="record.enableHttps !== 'off'">
            <a-tag color="green">已绑定: {{ record.certIdentifier || '默认证书' }}</a-tag>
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
              @confirm="handleDelete(record.name)"
            >
              <a-button type="link" size="small" danger>删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <!-- 创建/编辑域名抽屉 (1:1 还原 React 版 DomainForm 逻辑) -->
    <a-drawer
      :title="drawerState.isEdit ? '编辑域名' : '创建域名'"
      placement="right"
      width="560"
      :open="drawerState.visible"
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
            :rules="[{ required: true, message: '请选择关联证书' }]"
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
const certificateOptions = ref<{ label: string; value: string }[]>([]);

const columns = [
  { title: '域名', dataIndex: 'name', key: 'name', width: 220 },
  { title: '协议', key: 'enableHttps', width: 140 },
  { title: '证书绑定状态', key: 'certStatus', width: 220 },
  { title: '创建时间', dataIndex: 'createTime', key: 'createTime' },
  { title: '操作', key: 'action', width: 150 }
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

const fetchDomains = async () => {
  loading.value = true;
  try {
    const res = await request.get('/v1/domains') as any[];
    // 将 enableHttps 转为协议与标志
    dataSource.value = (res || []).map((d: any) => {
      // 兼容原有格式
      let enableHttps = 'off';
      if (d.certStatus === '已配置') {
        enableHttps = 'on';
      }
      return {
        ...d,
        enableHttps: d.enableHttps || enableHttps
      };
    });

    // 动态提取已有证书供绑定
    const certs = await request.get('/v1/tls-certificates') as any[];
    certificateOptions.value = (certs || []).map((c) => ({
      label: c.name,
      value: c.name
    }));
  } catch (error) {
    message.error('加载域名列表失败');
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
};

const showEditDrawer = (record: any) => {
  drawerState.visible = true;
  drawerState.isEdit = true;
  drawerState.editName = record.name;
  
  formState.name = record.name;
  formState.protocol = record.enableHttps === 'off' ? 'http' : 'https';
  formState.certIdentifier = record.certIdentifier || undefined;
  formState.mustHttps = record.enableHttps === 'force';
};

const closeDrawer = () => {
  drawerState.visible = false;
};

const handleDelete = (name: string) => {
  dataSource.value = dataSource.value.filter((d) => d.name !== name);
  message.success('删除域名成功');
};

const handleDrawerSubmit = async () => {
  try {
    await formRef.value.validate();
    
    let enableHttps = 'off';
    if (formState.protocol === 'https') {
      enableHttps = formState.mustHttps ? 'force' : 'on';
    }

    const now = new Date();
    const createTime = now.getFullYear() + '-' + 
                       String(now.getMonth() + 1).padStart(2, '0') + '-' + 
                       String(now.getDate()).padStart(2, '0') + ' ' + 
                       String(now.getHours()).padStart(2, '0') + ':' + 
                       String(now.getMinutes()).padStart(2, '0') + ':' + 
                       String(now.getSeconds()).padStart(2, '0');

    if (drawerState.isEdit) {
      const index = dataSource.value.findIndex((d) => d.name === drawerState.editName);
      if (index > -1) {
        dataSource.value[index] = {
          ...dataSource.value[index],
          enableHttps,
          certIdentifier: formState.certIdentifier
        };
      }
      message.success('更新域名配置成功');
    } else {
      if (dataSource.value.some((d) => d.name === formState.name)) {
        message.error('域名已存在');
        return;
      }
      dataSource.value.push({
        name: formState.name,
        enableHttps,
        certIdentifier: formState.certIdentifier,
        createTime
      });
      message.success('创建域名成功');
    }

    closeDrawer();
  } catch (err) {
    console.error(err);
  }
};

onMounted(() => {
  fetchDomains();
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
