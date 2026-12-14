<template>
  <a-drawer
    :open="open"
    :title="mode === 'add' ? '新增服务来源' : '编辑服务来源'"
    width="680"
    class="custom-drawer"
    @close="emit('close')"
  >
    <a-form layout="vertical" class="discovery-form">
      <a-form-item label="启用状态">
        <div style="display: flex; justify-content: space-between; align-items: center">
          <span>是否启用该服务发现源 (禁用时不发起任何网络连接与探测)</span>
          <a-switch v-model:checked="formState.enabled" />
        </div>
      </a-form-item>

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
        <a-input
          v-model:value="formState.id"
          placeholder="唯一标识，如 prod-nacos / static-gateway / eureka-center"
        />
      </a-form-item>

      <template v-if="formState.type === 'Nacos'">
        <div class="source-config-card">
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
                <a-input-password
                  v-model:value="formState.password"
                  :placeholder="mode === 'edit' ? '不修改则保持不变(清空会删除密码)' : '可选'"
                  autocomplete="new-password"
                />
              </a-form-item>
            </a-col>
          </a-row>
        </div>
      </template>

      <template v-else-if="formState.type === 'Eureka'">
        <div class="source-config-card">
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
                @click="formState.eureka_service_urls.splice(idx, 1)"
              >
                <template #icon><DeleteOutlined /></template>
              </a-button>
            </div>
            <a-button type="dashed" block @click="formState.eureka_service_urls.push({ url: '' })">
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
                  :placeholder="mode === 'edit' ? '不修改则保持不变' : '可选'"
                  autocomplete="new-password"
                />
              </a-form-item>
            </a-col>
          </a-row>
        </div>
      </template>

      <template v-else-if="formState.type === 'Dns'">
        <div class="source-config-card">
          <a-form-item label="服务名" required>
            <a-input
              v-model:value="formState.dns_service_name"
              placeholder="路由 lb:// 引用的服务名, 如 my-api"
            />
          </a-form-item>
          <a-form-item label="域名" required>
            <a-input
              v-model:value="formState.dns_domain"
              placeholder="待解析的域名, 如 api.example.com"
            />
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

        <div v-for="(svc, sIdx) in formState.services" :key="sIdx" class="service-card">
          <div class="service-header">
            <a-space align="center" style="width: 100%; justify-content: space-between;">
              <a-input
                v-model:value="svc.name"
                placeholder="服务名, 如 user-service"
                style="width: 320px"
              >
                <template #prefix><ApiOutlined style="color: #1677ff" /></template>
              </a-input>
              <a-button
                type="text"
                danger
                size="small"
                @click="formState.services.splice(sIdx, 1)"
              >
                <template #icon><DeleteOutlined /></template> 删除服务
              </a-button>
            </a-space>
          </div>

          <div class="instances-container">
            <div v-if="svc.instances.length > 0" class="instance-table-header">
              <span style="flex: 2">IP 地址</span>
              <span style="flex: 1">端口</span>
              <span style="flex: 1">权重</span>
              <span style="width: 60px; text-align: right">操作</span>
            </div>

            <div v-for="(inst, iIdx) in svc.instances" :key="iIdx" class="instance-item">
              <div class="instance-row">
                <a-input v-model:value="inst.ip" placeholder="例如 192.168.1.10" style="flex: 2" />
                <a-input-number
                  v-model:value="inst.port"
                  placeholder="端口"
                  :min="1"
                  :max="65535"
                  style="flex: 1"
                />
                <a-input-number
                  v-model:value="inst.weight"
                  placeholder="权重"
                  :min="0"
                  :max="1000"
                  style="flex: 1"
                />
                <div style="width: 60px; text-align: right">
                  <a-button
                    type="text"
                    danger
                    size="small"
                    @click="svc.instances.splice(iIdx, 1)"
                  >
                    <template #icon><DeleteOutlined /></template>
                  </a-button>
                </div>
              </div>

              <div class="metadata-section">
                <div class="meta-header">
                  <span class="meta-title">元数据配置 ({{ inst.metadata.length }})</span>
                  <a-button
                    type="link"
                    size="small"
                    class="add-meta-btn"
                    @click="inst.metadata.push({ key: '', value: '' })"
                  >
                    <template #icon><PlusOutlined /></template>添加键值
                  </a-button>
                </div>

                <div v-if="inst.metadata.length > 0" class="meta-list">
                  <div v-for="(m, mIdx) in inst.metadata" :key="mIdx" class="meta-item">
                    <a-input
                      v-model:value="m.key"
                      placeholder="Key (如 version)"
                      size="small"
                      style="flex: 1"
                    />
                    <span class="meta-colon">:</span>
                    <a-input
                      v-model:value="m.value"
                      placeholder="Value (如 v1.0)"
                      size="small"
                      style="flex: 1"
                    />
                    <a-button
                      type="text"
                      danger
                      size="small"
                      @click="inst.metadata.splice(mIdx, 1)"
                    >
                      <template #icon><CloseOutlined /></template>
                    </a-button>
                  </div>
                </div>
              </div>
            </div>

            <a-button
              type="dashed"
              block
              class="add-btn"
              @click="svc.instances.push(emptyInstance())"
            >
              <template #icon><PlusOutlined /></template> 添加实例
            </a-button>
          </div>
        </div>

        <a-button
          type="dashed"
          block
          class="add-service-btn"
          @click="formState.services.push(emptyService())"
        >
          <template #icon><PlusOutlined /></template> 添加新服务
        </a-button>
      </template>
    </a-form>

    <template #footer>
      <div class="drawer-footer">
        <a-space>
          <a-button @click="emit('close')">取消</a-button>
          <a-button type="primary" :loading="submitting" @click="handleSubmit">保存配置</a-button>
        </a-space>
      </div>
    </template>
  </a-drawer>
</template>

<script setup lang="ts">
import { ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import {
  ApiOutlined,
  CloseOutlined,
  CloudServerOutlined,
  ClusterOutlined,
  CompassOutlined,
  DeleteOutlined,
  GlobalOutlined,
  PlusOutlined,
} from '@ant-design/icons-vue';
import type { DiscoverySourceSummary, DiscoverySourceType } from '../../../types/console';

interface InstanceForm {
  ip: string;
  port: number | undefined;
  weight: number;
  metadata: { key: string; value: string }[];
}

interface ServiceForm {
  name: string;
  instances: InstanceForm[];
}

interface FormState {
  type: DiscoverySourceType;
  id: string;
  enabled: boolean;
  server_addr: string;
  namespace: string;
  group: string;
  username: string;
  password: string;
  services: ServiceForm[];
  dns_service_name: string;
  dns_domain: string;
  dns_port: number | undefined;
  dns_resolve_interval_secs: number;
  dns_ip_version: string;
  eureka_service_urls: { url: string }[];
  eureka_refresh_interval_secs: number;
  eureka_username: string;
  eureka_password: string;
}

const props = withDefaults(
  defineProps<{
    open: boolean;
    mode: 'add' | 'edit';
    record: DiscoverySourceSummary | null;
    submitting?: boolean;
  }>(),
  { submitting: false }
);

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'submit', payload: Record<string, unknown>): void;
}>();

const emptyInstance = (): InstanceForm => ({ ip: '', port: undefined, weight: 100, metadata: [] });
const emptyService = (): ServiceForm => ({ name: '', instances: [emptyInstance()] });

const emptyForm = (): FormState => ({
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
});

const formState = ref<FormState>(emptyForm());

watch(
  () => [props.open, props.mode, props.record] as const,
  ([isOpen, mode, record]) => {
    if (!isOpen) return;
    if (mode === 'add' || !record) {
      formState.value = emptyForm();
      return;
    }

    const c = (record.config || {}) as Record<string, any>;
    const services: ServiceForm[] = c.services
      ? Object.entries(c.services).map(([name, insts]: [string, any]) => ({
          name,
          instances: (insts || []).map((inst: any) => ({
            ip: inst.ip || '',
            port: inst.port,
            weight: inst.weight ?? 100,
            metadata: Object.entries(inst.metadata || {}).map(([k, v]: [string, any]) => ({
              key: k,
              value: String(v ?? ''),
            })),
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
      password: record.type === 'Nacos' && c.password === '******' ? '******' : '',
      services: services.length ? services : [emptyService()],
      dns_service_name: c.service_name || '',
      dns_domain: c.domain || '',
      dns_port: c.port ?? undefined,
      dns_resolve_interval_secs: c.resolve_interval_secs ?? 30,
      dns_ip_version: c.ip_version || 'ipv4',
      eureka_service_urls: eurekaUrls.length ? eurekaUrls : [{ url: '' }],
      eureka_refresh_interval_secs: c.refresh_interval_secs ?? 5,
      eureka_username: c.username || '',
      eureka_password: record.type === 'Eureka' && c.password === '******' ? '******' : '',
    };
  },
  { immediate: true }
);

const buildPayload = (): Record<string, unknown> | null => {
  const f = formState.value;
  if (f.type === 'Static') {
    const services: Record<string, unknown[]> = {};
    for (const svc of f.services) {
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
      services[svc.name] = svc.instances.map((inst) => {
        const metadata: Record<string, string> = {};
        for (const m of inst.metadata) {
          if (m.key) metadata[m.key] = m.value;
        }
        return { ip: inst.ip, port: Number(inst.port), weight: inst.weight, metadata };
      });
    }
    return { type: 'Static', id: f.id, enabled: f.enabled, services };
  }

  if (f.type === 'Dns') {
    if (!f.dns_service_name) {
      message.warning('请填写服务名');
      return null;
    }
    if (!f.dns_domain) {
      message.warning('请填写域名');
      return null;
    }
    return {
      type: 'Dns',
      id: f.id,
      enabled: f.enabled,
      service_name: f.dns_service_name,
      domain: f.dns_domain,
      port: f.dns_port ?? null,
      resolve_interval_secs: f.dns_resolve_interval_secs,
      ip_version: f.dns_ip_version,
    };
  }

  if (f.type === 'Eureka') {
    const urls = f.eureka_service_urls.map((item) => item.url.trim()).filter(Boolean);
    if (urls.length === 0) {
      message.warning('请至少填写一个 Eureka 服务器 URL');
      return null;
    }
    return {
      type: 'Eureka',
      id: f.id,
      enabled: f.enabled,
      service_urls: urls,
      refresh_interval_secs: f.eureka_refresh_interval_secs || 5,
      username: f.eureka_username || null,
      password: f.eureka_password || null,
    };
  }

  if (!f.server_addr.trim()) {
    message.warning('请填写 Nacos 服务器地址');
    return null;
  }

  return {
    type: 'Nacos',
    id: f.id,
    enabled: f.enabled,
    server_addr: f.server_addr.trim(),
    namespace: f.namespace || null,
    group: f.group || null,
    username: f.username || null,
    password: f.password || null,
  };
};

const handleSubmit = () => {
  if (!formState.value.id) {
    message.warning('请填写 ID');
    return;
  }
  const payload = buildPayload();
  if (!payload) return;
  emit('submit', payload);
};
</script>

<style scoped>
.discovery-form {
  padding-bottom: 24px;
}

.source-config-card {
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
}

.service-header {
  background: #f8fafc;
  padding: 12px 16px;
  border-bottom: 1px solid #e2e8f0;
}

.instances-container {
  padding: 16px;
}

.instance-table-header {
  display: flex;
  gap: 12px;
  font-size: 12px;
  font-weight: 500;
  color: #64748b;
  margin-bottom: 8px;
  padding: 0 8px;
}

.instance-item {
  background: #f8fafc;
  border: 1px solid #f1f5f9;
  border-radius: 6px;
  padding: 12px;
  margin-bottom: 12px;
}

.instance-row {
  display: flex;
  gap: 12px;
  align-items: center;
}

.metadata-section {
  margin-top: 12px;
  padding-top: 8px;
  border-top: 1px dashed #e2e8f0;
}

.meta-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 6px;
}

.meta-title {
  font-size: 12px;
  color: #64748b;
}

.add-meta-btn {
  padding: 0;
  font-size: 12px;
  height: auto;
}

.meta-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.meta-item {
  display: flex;
  gap: 8px;
  align-items: center;
}

.meta-colon {
  color: #94a3b8;
}

.add-btn {
  margin-top: 8px;
}

.add-service-btn {
  margin-top: 8px;
  height: 40px;
}

.drawer-footer {
  display: flex;
  justify-content: flex-end;
}
</style>
