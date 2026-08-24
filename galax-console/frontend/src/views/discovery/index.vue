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
          <a-tag :color="typeColor(record.type)">{{ record.type }}</a-tag>
        </template>
        <template v-else-if="column.key === 'detail'">
          <span v-if="record.type === 'Nacos'">{{ record.config.server_addr }}</span>
          <span v-else-if="record.type === 'Dns'">{{ record.config.domain }}:{{ record.config.port ?? '80/443' }}</span>
          <span v-else-if="record.type === 'Eureka'">{{ (record.config.service_urls || []).join(', ') }}</span>
          <span v-else>服务数: {{ Object.keys(record.config.services || {}).length }}</span>
        </template>
        <template v-else-if="column.key === 'enabled'">
          <a-switch
            :checked="record.enabled !== false"
            :loading="record._toggling"
            @change="(checked: boolean) => handleToggle(record, checked)"
          />
        </template>
        <template v-else-if="column.key === 'active'">
          <a-tag v-if="record.enabled === false" color="default">已停用</a-tag>
          <a-tag v-else-if="record.active" color="green">已生效</a-tag>
          <a-tag v-else color="warning">未生效</a-tag>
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
      width="680"
      class="custom-drawer"
      @close="closeDrawer"
    >
      <a-form layout="vertical" class="discovery-form">
        <!-- 启用状态 -->
        <a-form-item label="启用状态">
          <div style="display: flex; justify-content: space-between; align-items: center">
            <span>是否启用该服务发现源 (禁用时不发起任何网络连接与探测)</span>
            <a-switch v-model:checked="formState.enabled" />
          </div>
        </a-form-item>

        <!-- 来源类型：分段/胶囊风格 -->
        <a-form-item label="来源类型">
          <a-radio-group v-model:value="formState.type" button-style="solid" size="middle">
            <a-radio-button value="Static">
              <ClusterOutlined style="margin-right: 6px" />静态 (Static)
            </a-radio-button>
            <a-radio-button value="Nacos">
              <CloudServerOutlined style="margin-right: 6px" />Nacos
            </a-radio-button>
            <a-radio-button value="Eureka">
              <CompassOutlined style="margin-right: 6px" />Eureka
            </a-radio-button>
            <a-radio-button value="Dns">
              <GlobalOutlined style="margin-right: 6px" />DNS
            </a-radio-button>
          </a-radio-group>
        </a-form-item>

        <a-form-item label="来源 ID" required>
          <a-input v-model:value="formState.id" placeholder="唯一标识，如 prod-nacos / static-gateway / eureka-center" />
        </a-form-item>

        <template v-if="formState.type === 'Nacos'">
          <div class="nacos-config-card">
            <a-form-item label="服务器地址" required>
              <a-input v-model:value="formState.server_addr" placeholder="如 http://127.0.0.1:8848" />
            </a-form-item>
            <a-form-item label="命名空间 (namespace)">
              <a-input v-model:value="formState.namespace" placeholder="可选，留空为 public" />
            </a-form-item>
            <a-form-item label="分组 (group)">
              <a-input v-model:value="formState.group" placeholder="可选，默认 DEFAULT_GROUP" />
            </a-form-item>
            <a-row :gutter="16">
              <a-col :span="12">
                <a-form-item label="用户名">
                  <a-input v-model:value="formState.username" placeholder="可选" autocomplete="off" />
                </a-form-item>
              </a-col>
              <a-col :span="12">
                <a-form-item label="密码">
                  <!-- 密码不回显(列表接口已脱敏):编辑时以哨兵 ****** 回填,
                       「不修改」(保留 ******)保存则保持不变;
                       注意:清空输入框提交会把密码删除(提交 null) -->
                  <a-input-password
                    v-model:value="formState.password"
                    :placeholder="drawerMode === 'edit' ? '不修改则保持不变(清空会删除密码)' : '可选'"
                    autocomplete="new-password"
                  />
                </a-form-item>
              </a-col>
            </a-row>
          </div>
        </template>

        <template v-else-if="formState.type === 'Eureka'">
          <div class="nacos-config-card">
            <a-form-item label="服务器 URL" required>
              <div
                v-for="(item, idx) in formState.eureka_service_urls"
                :key="idx"
                style="display: flex; gap: 8px; margin-bottom: 8px"
              >
                <a-input
                  v-model:value="item.url"
                  placeholder="如 http://127.0.0.1:8761/eureka"
                  style="flex: 1"
                />
                <a-button
                  type="text"
                  danger
                  :disabled="formState.eureka_service_urls.length <= 1"
                  @click="removeEurekaUrl(idx)"
                >
                  <template #icon><DeleteOutlined /></template>
                </a-button>
              </div>
              <a-button type="dashed" block @click="addEurekaUrl">
                <template #icon><PlusOutlined /></template> 添加服务器 URL
              </a-button>
            </a-form-item>
            <a-row :gutter="16">
              <a-col :span="8">
                <a-form-item label="刷新周期 (秒)">
                  <a-input-number
                    v-model:value="formState.eureka_refresh_interval_secs"
                    :min="1"
                    :max="3600"
                    style="width: 100%"
                  />
                  <span class="form-hint">默认 5 秒</span>
                </a-form-item>
              </a-col>
              <a-col :span="8">
                <a-form-item label="用户名">
                  <a-input v-model:value="formState.eureka_username" placeholder="可选" autocomplete="off" />
                </a-form-item>
              </a-col>
              <a-col :span="8">
                <a-form-item label="密码">
                  <a-input-password
                    v-model:value="formState.eureka_password"
                    :placeholder="drawerMode === 'edit' ? '不修改则保持不变' : '可选'"
                    autocomplete="new-password"
                  />
                </a-form-item>
              </a-col>
            </a-row>
          </div>
        </template>

        <template v-else-if="formState.type === 'Dns'">
          <div class="nacos-config-card">
            <a-form-item label="服务名" required>
              <a-input v-model:value="formState.dns_service_name" placeholder="路由 lb:// 引用的服务名, 如 my-api" />
            </a-form-item>
            <a-form-item label="域名" required>
              <a-input v-model:value="formState.dns_domain" placeholder="待解析的域名, 如 api.example.com" />
            </a-form-item>
            <a-row :gutter="16">
              <a-col :span="8">
                <a-form-item label="端口">
                  <a-input-number
                    v-model:value="formState.dns_port"
                    placeholder="留空自动 80/443"
                    :min="1"
                    :max="65535"
                    style="width: 100%"
                  />
                </a-form-item>
              </a-col>
              <a-col :span="8">
                <a-form-item label="解析间隔 (秒)">
                  <a-input-number
                    v-model:value="formState.dns_resolve_interval_secs"
                    :min="0"
                    :max="86400"
                    style="width: 100%"
                  />
                  <span class="form-hint">0 = 仅解析一次, 默认 30</span>
                </a-form-item>
              </a-col>
              <a-col :span="8">
                <a-form-item label="IP 版本">
                  <a-select v-model:value="formState.dns_ip_version" style="width: 100%">
                    <a-select-option value="ipv4">仅 IPv4</a-select-option>
                    <a-select-option value="ipv6">仅 IPv6</a-select-option>
                    <a-select-option value="both">IPv4 + IPv6</a-select-option>
                  </a-select>
                </a-form-item>
              </a-col>
            </a-row>
          </div>
        </template>

        <template v-else>
          <div class="section-title">服务列表</div>

          <div
            v-for="(svc, sIdx) in formState.services"
            :key="sIdx"
            class="service-card"
          >
            <!-- 服务头部 -->
            <div class="service-header">
              <a-space align="center" style="width: 100%; justify-content: space-between;">
                <a-input
                  v-model:value="svc.name"
                  placeholder="服务名, 如 user-service"
                  style="width: 320px"
                >
                  <template #prefix><ApiOutlined style="color: #1677ff" /></template>
                </a-input>
                <a-button type="text" danger size="small" @click="removeService(sIdx)">
                  <template #icon><DeleteOutlined /></template> 删除服务
                </a-button>
              </a-space>
            </div>

            <!-- 实例列表容器 -->
            <div class="instances-container">
              <div v-if="svc.instances.length > 0" class="instance-table-header">
                <span style="flex: 2">IP 地址</span>
                <span style="flex: 1">端口</span>
                <span style="flex: 1">权重</span>
                <span style="width: 60px; text-align: right">操作</span>
              </div>

              <div
                v-for="(inst, iIdx) in svc.instances"
                :key="iIdx"
                class="instance-item"
              >
                <div class="instance-row">
                  <a-input v-model:value="inst.ip" placeholder="例如 192.168.1.10" style="flex: 2" />
                  <a-input-number v-model:value="inst.port" placeholder="端口" :min="1" :max="65535" style="flex: 1" />
                  <a-input-number v-model:value="inst.weight" placeholder="权重" :min="0" :max="1000" style="flex: 1" />
                  <div style="width: 60px; text-align: right">
                    <a-button type="text" danger size="small" @click="removeInstance(sIdx, iIdx)">
                      <template #icon><DeleteOutlined /></template>
                    </a-button>
                  </div>
                </div>

                <!-- 元数据配置区块 -->
                <div class="metadata-section">
                  <div class="meta-header">
                    <span class="meta-title">元数据配置 ({{ inst.metadata.length }})</span>
                    <a-button type="link" size="small" class="add-meta-btn" @click="addMeta(sIdx, iIdx)">
                      <template #icon><PlusOutlined /></template>添加键值
                    </a-button>
                  </div>

                  <div v-if="inst.metadata.length > 0" class="meta-list">
                    <div v-for="(m, mIdx) in inst.metadata" :key="mIdx" class="meta-item">
                      <a-input v-model:value="m.key" placeholder="Key (如 version)" size="small" style="flex: 1" />
                      <span class="meta-colon">:</span>
                      <a-input v-model:value="m.value" placeholder="Value (如 v1.0)" size="small" style="flex: 1" />
                      <a-button type="text" danger size="small" @click="removeMeta(sIdx, iIdx, mIdx)">
                        <template #icon><CloseOutlined /></template>
                      </a-button>
                    </div>
                  </div>
                </div>
              </div>

              <a-button type="dashed" block class="add-btn" @click="addInstance(sIdx)">
                <template #icon><PlusOutlined /></template> 添加实例
              </a-button>
            </div>
          </div>

          <a-button type="dashed" block class="add-service-btn" @click="addService">
            <template #icon><PlusOutlined /></template> 添加新服务
          </a-button>
        </template>
      </a-form>

      <template #footer>
        <div class="drawer-footer">
          <a-space>
            <a-button @click="closeDrawer">取消</a-button>
            <a-button type="primary" :loading="submitting" @click="handleSubmit">保存配置</a-button>
          </a-space>
        </div>
      </template>
    </a-drawer>
  </div>
</template>

<script setup lang="ts">
import { ref, onMounted } from 'vue';
import { message } from 'ant-design-vue';
import {
  RedoOutlined,
  PlusOutlined,
  DeleteOutlined,
  CloseOutlined,
  ClusterOutlined,
  CloudServerOutlined,
  GlobalOutlined,
  CompassOutlined,
  ApiOutlined,
} from '@ant-design/icons-vue';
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
  { title: '启用', key: 'enabled', width: 90 },
  { title: '运行状态', key: 'active', width: 100 },
  { title: '操作', key: 'action', width: 140 },
];

function typeColor(type: string): string {
  switch (type) {
    case 'Nacos': return 'blue';
    case 'Dns': return 'purple';
    case 'Eureka': return 'green';
    default: return 'orange';
  }
}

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
  type: 'Static' | 'Nacos' | 'Dns' | 'Eureka';
  id: string;
  enabled: boolean;
  // Nacos
  server_addr: string;
  namespace: string;
  group: string;
  username: string;
  password: string;
  // Static
  services: Service[];
  // Dns
  dns_service_name: string;
  dns_domain: string;
  dns_port: number | undefined;
  dns_resolve_interval_secs: number;
  dns_ip_version: string;
  // Eureka
  eureka_service_urls: { url: string }[];
  eureka_refresh_interval_secs: number;
  eureka_username: string;
  eureka_password: string;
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
    enabled: true,
    server_addr: '',
    namespace: '',
    group: '',
    username: '',
    password: '',
    services: [emptyService()],
    dns_service_name: '',
    dns_domain: '',
    dns_port: undefined,
    dns_resolve_interval_secs: 30,
    dns_ip_version: 'ipv4',
    eureka_service_urls: [{ url: '' }],
    eureka_refresh_interval_secs: 5,
    eureka_username: '',
    eureka_password: '',
  };
}

const formState = ref<FormState>(emptyForm());

function addEurekaUrl() {
  formState.value.eureka_service_urls.push({ url: '' });
}
function removeEurekaUrl(idx: number) {
  formState.value.eureka_service_urls.splice(idx, 1);
}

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

async function handleToggle(record: any, checked: boolean) {
  record._toggling = true;
  try {
    await request.post(`/discovery-sources/${encodeURIComponent(record.id)}/toggle`, { enabled: checked });
    record.enabled = checked;
    message.success(`已${checked ? '启用' : '停用'}服务来源 [${record.id}]`);
    fetchSources();
  } catch (e: any) {
    message.error(e?.response?.data?.message || '切换状态失败');
  } finally {
    record._toggling = false;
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
  const eurekaUrls = (c.service_urls || []).map((u: string) => ({ url: u }));
  formState.value = {
    type: record.type,
    id: record.id,
    enabled: record.enabled !== false,
    server_addr: c.server_addr || '',
    namespace: c.namespace || '',
    group: c.group || '',
    username: c.username || '',
    // 编辑时以哨兵回填:后端识别 ****** 时保留原密码(防止字面量覆盖真实口令)
    password: drawerMode.value === 'edit' && record.type === 'Nacos' ? '******' : c.password || '',
    services: services.length ? services : [emptyService()],
    dns_service_name: c.service_name || '',
    dns_domain: c.domain || '',
    dns_port: c.port ?? undefined,
    dns_resolve_interval_secs: c.resolve_interval_secs ?? 30,
    dns_ip_version: c.ip_version || 'ipv4',
    eureka_service_urls: eurekaUrls.length ? eurekaUrls : [{ url: '' }],
    eureka_refresh_interval_secs: c.refresh_interval_secs ?? 5,
    eureka_username: c.username || '',
    eureka_password: drawerMode.value === 'edit' && record.type === 'Eureka' ? '******' : c.password || '',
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
    return { type: 'Static', id: formState.value.id, enabled: formState.value.enabled, services };
  }
  if (formState.value.type === 'Dns') {
    if (!formState.value.dns_service_name) {
      message.warning('请填写服务名');
      return null;
    }
    if (!formState.value.dns_domain) {
      message.warning('请填写域名');
      return null;
    }
    return {
      type: 'Dns',
      id: formState.value.id,
      enabled: formState.value.enabled,
      service_name: formState.value.dns_service_name,
      domain: formState.value.dns_domain,
      port: formState.value.dns_port ?? null,
      resolve_interval_secs: formState.value.dns_resolve_interval_secs,
      ip_version: formState.value.dns_ip_version,
    };
  }
  if (formState.value.type === 'Eureka') {
    const urls = formState.value.eureka_service_urls
      .map(item => item.url.trim())
      .filter(Boolean);
    if (urls.length === 0) {
      message.warning('请至少填写一个 Eureka 服务器 URL');
      return null;
    }
    return {
      type: 'Eureka',
      id: formState.value.id,
      enabled: formState.value.enabled,
      service_urls: urls,
      refresh_interval_secs: formState.value.eureka_refresh_interval_secs || 5,
      username: formState.value.eureka_username || null,
      password: formState.value.eureka_password || null,
    };
  }
  return {
    type: 'Nacos',
    id: formState.value.id,
    enabled: formState.value.enabled,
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
.discovery-form {
  padding-bottom: 24px;
}

.nacos-config-card {
  background: #f8fafc;
  border: 1px solid #e2e8f0;
  border-radius: 8px;
  padding: 16px;
  margin-top: 8px;
}

.form-hint {
  font-size: 12px;
  color: #94a3b8;
}

.section-title {
  font-weight: 600;
  font-size: 14px;
  color: #1e293b;
  margin-top: 16px;
  margin-bottom: 12px;
}

.service-card {
  border: 1px solid #e2e8f0;
  border-radius: 8px;
  background: #ffffff;
  margin-bottom: 16px;
  overflow: hidden;
  box-shadow: 0 1px 3px 0 rgba(0, 0, 0, 0.02);
  transition: all 0.2s ease-in-out;
}

.service-card:hover {
  border-color: #93c5fd;
  box-shadow: 0 2px 8px 0 rgba(22, 119, 255, 0.08);
}

.service-header {
  background: #f8fafc;
  padding: 10px 14px;
  border-bottom: 1px solid #f1f5f9;
}

.instances-container {
  padding: 14px;
}

.instance-table-header {
  display: flex;
  gap: 12px;
  padding: 6px 10px;
  font-size: 12px;
  color: #64748b;
  font-weight: 500;
  background: #f1f5f9;
  border-radius: 4px;
  margin-bottom: 8px;
}

.instance-item {
  background: #fafafa;
  border: 1px solid #e2e8f0;
  border-radius: 6px;
  padding: 10px 12px;
  margin-bottom: 10px;
}

.instance-row {
  display: flex;
  gap: 10px;
  align-items: center;
}

.metadata-section {
  margin-top: 10px;
  padding-top: 8px;
  border-top: 1px dashed #cbd5e1;
}

.meta-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
}

.meta-title {
  font-size: 12px;
  color: #64748b;
  font-weight: 500;
}

.add-meta-btn {
  font-size: 12px;
  padding: 0;
  height: auto;
}

.meta-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
  margin-top: 8px;
  background: #ffffff;
  padding: 8px;
  border-radius: 4px;
  border: 1px solid #f1f5f9;
}

.meta-item {
  display: flex;
  align-items: center;
  gap: 6px;
}

.meta-colon {
  color: #94a3b8;
  font-weight: bold;
}

.add-btn {
  border-radius: 6px;
  color: #475569;
  margin-top: 4px;
}

.add-service-btn {
  height: 38px;
  border-radius: 8px;
  border-color: #cbd5e1;
  color: #1e293b;
  font-weight: 500;
}

.drawer-footer {
  display: flex;
  justify-content: flex-end;
}
</style>
