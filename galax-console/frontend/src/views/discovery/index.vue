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
      width="640"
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
          <div
            v-for="(svc, sIdx) in formState.services"
            :key="sIdx"
            style="border: 1px solid #f0f0f0; padding: 12px; margin-bottom: 12px; border-radius: 4px;"
          >
            <a-row :gutter="8" align="middle">
              <a-col :span="10">
                <a-input v-model:value="svc.name" placeholder="服务名,如 user-service" addon-before="服务名" />
              </a-col>
              <a-col :span="14" style="text-align: right">
                <a-button type="link" danger size="small" @click="removeService(sIdx)">删除服务</a-button>
              </a-col>
            </a-row>
            <a-row v-if="svc.instances.length > 0" :gutter="8" class="instance-header">
              <a-col :span="8">IP</a-col>
              <a-col :span="4">端口</a-col>
              <a-col :span="4">权重</a-col>
              <a-col :span="8" style="text-align: right">操作</a-col>
            </a-row>
            <div v-for="(inst, iIdx) in svc.instances" :key="iIdx" style="margin-top: 8px;">
              <a-row :gutter="8" align="middle">
                <a-col :span="8">
                  <a-input v-model:value="inst.ip" placeholder="IP" />
                </a-col>
                <a-col :span="4">
                  <a-input-number v-model:value="inst.port" placeholder="端口" :min="1" :max="65535" style="width: 100%" />
                </a-col>
                <a-col :span="4">
                  <a-input-number v-model:value="inst.weight" placeholder="权重" :min="0" :max="1000" style="width: 100%" />
                </a-col>
                <a-col :span="8" style="text-align: right">
                  <a-button type="link" danger size="small" @click="removeInstance(sIdx, iIdx)">删除实例</a-button>
                </a-col>
              </a-row>
              <div class="metadata-block">
                <div class="meta-label">元数据</div>
                <a-row v-for="(m, mIdx) in inst.metadata" :key="mIdx" :gutter="8" align="middle" style="margin-top: 4px;">
                  <a-col :span="8">
                    <a-input v-model:value="m.key" placeholder="键,如 version" />
                  </a-col>
                  <a-col :span="8">
                    <a-input v-model:value="m.value" placeholder="值,如 v1" />
                  </a-col>
                  <a-col :span="8" style="text-align: right">
                    <a-button type="link" danger size="small" @click="removeMeta(sIdx, iIdx, mIdx)">删除</a-button>
                  </a-col>
                </a-row>
                <a-button type="dashed" size="small" style="margin-top: 4px" @click="addMeta(sIdx, iIdx)">+ 添加元数据</a-button>
              </div>
            </div>
            <a-button type="dashed" size="small" block style="margin-top: 8px" @click="addInstance(sIdx)">+ 添加实例</a-button>
          </div>
          <a-button type="dashed" block @click="addService">+ 添加服务</a-button>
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

interface Instance {
  ip: string;
  port: number | undefined;
  weight: number;
  metadata: { key: string; value: string }[];
}
interface Service {
  name: string;
  instances: Instance[];
}
interface FormState {
  type: 'Static' | 'Nacos';
  id: string;
  server_addr: string;
  namespace: string;
  group: string;
  username: string;
  password: string;
  services: Service[];
}

function emptyInstance(): Instance {
  return { ip: '', port: undefined, weight: 100, metadata: [] };
}
function emptyService(): Service {
  return { name: '', instances: [emptyInstance()] };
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
    services: [emptyService()],
  };
}

const formState = ref<FormState>(emptyForm());

function addService() {
  formState.value.services.push(emptyService());
}
function removeService(idx: number) {
  formState.value.services.splice(idx, 1);
}
function addInstance(sIdx: number) {
  formState.value.services[sIdx].instances.push(emptyInstance());
}
function removeInstance(sIdx: number, iIdx: number) {
  formState.value.services[sIdx].instances.splice(iIdx, 1);
}
function addMeta(sIdx: number, iIdx: number) {
  formState.value.services[sIdx].instances[iIdx].metadata.push({ key: '', value: '' });
}
function removeMeta(sIdx: number, iIdx: number, mIdx: number) {
  formState.value.services[sIdx].instances[iIdx].metadata.splice(mIdx, 1);
}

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
  const services: Service[] = c.services
    ? Object.entries(c.services).map(([name, insts]: [string, any]) => ({
        name,
        instances: (insts || []).map((inst: any) => ({
          ip: inst.ip || '',
          port: inst.port,
          weight: inst.weight ?? 100,
          metadata: Object.entries(inst.metadata || {}).map(([k, v]: [string, any]) => ({ key: k, value: String(v ?? '') })),
        })),
      }))
    : [];
  formState.value = {
    type: record.type,
    id: record.id,
    server_addr: c.server_addr || '',
    namespace: c.namespace || '',
    group: c.group || '',
    username: c.username || '',
    password: c.password || '',
    services: services.length ? services : [emptyService()],
  };
  drawerVisible.value = true;
}

function closeDrawer() {
  drawerVisible.value = false;
}

function buildPayload(): any | null {
  if (formState.value.type === 'Static') {
    const services: Record<string, any[]> = {};
    for (const svc of formState.value.services) {
      if (!svc.name) {
        message.warning('请填写服务名');
        return null;
      }
      for (const inst of svc.instances) {
        if (!inst.ip || !inst.port) {
          message.warning(`服务 [${svc.name}] 的实例 IP 和端口不能为空`);
          return null;
        }
      }
      services[svc.name] = svc.instances.map(inst => {
        const metadata: Record<string, string> = {};
        for (const m of inst.metadata) {
          if (m.key) metadata[m.key] = m.value;
        }
        return { ip: inst.ip, port: Number(inst.port), weight: inst.weight, metadata };
      });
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

<style scoped>
.instance-header {
  margin-top: 8px;
  padding: 4px 0;
  font-size: 12px;
  font-weight: 500;
  color: rgba(0, 0, 0, 0.45);
}
.metadata-block {
  margin-top: 8px;
  padding-left: 12px;
  border-left: 2px solid #f0f0f0;
}
.meta-label {
  font-size: 12px;
  color: rgba(0, 0, 0, 0.45);
  margin-bottom: 2px;
}
</style>
