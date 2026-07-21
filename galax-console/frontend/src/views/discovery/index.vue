<template>
  <div>
    <h3 style="margin-bottom: 24px; font-weight: bold">服务来源</h3>
    <div style="margin-bottom: 16px">
      <a-space>
        <a-button type="primary" @click="showAddDrawer">新增服务来源</a-button>
        <a-button @click="fetchSources">
          <template #icon><RedoOutlined /></template>
        </a-button>
      </a-space>
    </div>

    <a-table
      :loading="loading"
      :dataSource="dataSource"
      :columns="columns"
      rowKey="id"
      bordered
      :pagination="false"
    >
      <template #bodyCell="{ column, record }">
        <template v-if="column.key === 'type'">
          <a-tag :color="record.type === 'Nacos' ? 'blue' : 'orange'">{{ record.type }}</a-tag>
        </template>
        <template v-else-if="column.key === 'detail'">
          <span v-if="record.type === 'Nacos'">{{ record.config.server_addr }}</span>
          <span v-else>服务数: {{ Object.keys(record.config.services || {}).length }}</span>
        </template>
        <template v-else-if="column.key === 'active'">
          <a-tag v-if="record.active" color="green">已生效</a-tag>
          <a-tag v-else color="default">未生效</a-tag>
        </template>
        <template v-else-if="column.key === 'action'">
          <a-space>
            <a-button type="link" size="small" @click="showEditDrawer(record)">编辑</a-button>
            <a-popconfirm
              title="确定要删除这个服务来源吗？"
              ok-text="确定"
              cancel-text="取消"
              @confirm="handleDelete(record.id)"
            >
              <a-button type="link" danger size="small">删除</a-button>
            </a-popconfirm>
          </a-space>
        </template>
      </template>
    </a-table>

    <a-drawer
      :open="drawerVisible"
      :title="drawerMode === 'add' ? '新增服务来源' : '编辑服务来源'"
      width="560"
      @close="closeDrawer"
    >
      <a-form layout="vertical">
        <a-form-item label="来源类型">
          <a-radio-group v-model:value="formState.type">
            <a-radio value="Static">静态(Static)</a-radio>
            <a-radio value="Nacos">Nacos</a-radio>
          </a-radio-group>
        </a-form-item>
        <a-form-item label="ID" required>
          <a-input v-model:value="formState.id" placeholder="唯一标识,如 prod-nacos" />
        </a-form-item>

        <template v-if="formState.type === 'Nacos'">
          <a-form-item label="服务器地址" required>
            <a-input v-model:value="formState.server_addr" placeholder="如 http://127.0.0.1:8848" />
          </a-form-item>
          <a-form-item label="命名空间(namespace)">
            <a-input v-model:value="formState.namespace" placeholder="可选,留空为 public" />
          </a-form-item>
          <a-form-item label="分组(group)">
            <a-input v-model:value="formState.group" placeholder="可选,默认 DEFAULT_GROUP" />
          </a-form-item>
          <a-form-item label="用户名">
            <a-input v-model:value="formState.username" placeholder="可选" />
          </a-form-item>
          <a-form-item label="密码">
            <a-input-password v-model:value="formState.password" placeholder="可选" />
          </a-form-item>
        </template>

        <template v-else>
          <a-form-item label="静态服务实例(JSON)" required>
            <a-textarea
              v-model:value="formState.servicesJson"
              :rows="10"
              placeholder='{"user-service":[{"ip":"10.0.0.1","port":8080,"weight":100,"tags":["v1"]}]}'
            />
            <div style="color: #999; font-size: 12px; margin-top: 4px">
              键为服务名,值为实例列表;instance_id 可省略(自动生成)
            </div>
          </a-form-item>
        </template>
      </a-form>

      <template #footer>
        <a-space>
          <a-button @click="closeDrawer">取消</a-button>
          <a-button type="primary" :loading="submitting" @click="handleSubmit">保存</a-button>
        </a-space>
      </template>
    </a-drawer>
  </div>
</template>

<script setup lang="ts">
import { ref, onMounted } from 'vue';
import { message } from 'ant-design-vue';
import { RedoOutlined } from '@ant-design/icons-vue';
import request from '../../utils/request';

const loading = ref(false);
const submitting = ref(false);
const dataSource = ref<any[]>([]);
const drawerVisible = ref(false);
const drawerMode = ref<'add' | 'edit'>('add');
const editingId = ref('');

const columns = [
  { title: 'ID', dataIndex: 'id', key: 'id' },
  { title: '类型', dataIndex: 'type', key: 'type', width: 100 },
  { title: '详情', key: 'detail' },
  { title: '运行状态', key: 'active', width: 100 },
  { title: '操作', key: 'action', width: 140 },
];

interface FormState {
  type: 'Static' | 'Nacos';
  id: string;
  server_addr: string;
  namespace: string;
  group: string;
  username: string;
  password: string;
  servicesJson: string;
}

function emptyForm(): FormState {
  return {
    type: 'Static',
    id: '',
    server_addr: '',
    namespace: '',
    group: '',
    username: '',
    password: '',
    servicesJson:
      '{\n  "user-service": [\n    {"ip": "127.0.0.1", "port": 8080, "weight": 100, "tags": []}\n  ]\n}',
  };
}

const formState = ref<FormState>(emptyForm());

async function fetchSources() {
  loading.value = true;
  try {
    dataSource.value = await request.get('/discovery-sources');
  } catch {
    message.error('加载服务来源失败');
  } finally {
    loading.value = false;
  }
}

function showAddDrawer() {
  drawerMode.value = 'add';
  editingId.value = '';
  formState.value = emptyForm();
  drawerVisible.value = true;
}

function showEditDrawer(record: any) {
  drawerMode.value = 'edit';
  editingId.value = record.id;
  const c = record.config || {};
  formState.value = {
    type: record.type,
    id: record.id,
    server_addr: c.server_addr || '',
    namespace: c.namespace || '',
    group: c.group || '',
    username: c.username || '',
    password: c.password || '',
    servicesJson: c.services ? JSON.stringify(c.services, null, 2) : '{}',
  };
  drawerVisible.value = true;
}

function closeDrawer() {
  drawerVisible.value = false;
}

function buildPayload(): any | null {
  if (formState.value.type === 'Static') {
    let services: unknown;
    try {
      services = JSON.parse(formState.value.servicesJson || '{}');
    } catch {
      message.error('静态服务实例 JSON 格式错误');
      return null;
    }
    return { type: 'Static', id: formState.value.id, services };
  }
  return {
    type: 'Nacos',
    id: formState.value.id,
    server_addr: formState.value.server_addr,
    namespace: formState.value.namespace || null,
    group: formState.value.group || null,
    username: formState.value.username || null,
    password: formState.value.password || null,
  };
}

async function handleSubmit() {
  if (!formState.value.id) {
    message.warning('请填写 ID');
    return;
  }
  const payload = buildPayload();
  if (!payload) return;
  submitting.value = true;
  try {
    if (drawerMode.value === 'add') {
      await request.post('/discovery-sources', payload);
      message.success('添加成功');
    } else {
      await request.put(`/discovery-sources/${encodeURIComponent(editingId.value)}`, payload);
      message.success('更新成功');
    }
    drawerVisible.value = false;
    fetchSources();
  } catch (e: any) {
    message.error(e?.response?.data?.message || '保存失败');
  } finally {
    submitting.value = false;
  }
}

async function handleDelete(id: string) {
  try {
    await request.delete(`/discovery-sources/${encodeURIComponent(id)}`);
    message.success('删除成功');
    fetchSources();
  } catch (e: any) {
    message.error(e?.response?.data?.message || '删除失败');
  }
}

onMounted(() => {
  fetchSources();
});
</script>
