<template>
  <!-- 编辑服务级配置抽屉表单 -->
  <AppDrawer
    title="编辑服务级配置"
    size="sm"
    :open="open"
    :dirty="isDirty"
    :submitting="submitting"
    submit-text="保存"
    @close="emit('close')"
    @submit="handleSubmit"
  >
    <a-form ref="formRef" :model="formState" layout="vertical" scroll-to-first-error>
      <a-form-item label="服务名称">
        <a-input v-model:value="formState.name" disabled />
      </a-form-item>

      <a-form-item label="服务发现类型">
        <a-input v-model:value="formState.type" disabled />
      </a-form-item>

      <a-form-item label="服务物理端口">
        <a-input-number v-model:value="formState.port" class="field-full" disabled />
      </a-form-item>

      <a-form-item
        label="负载均衡算法"
        name="lbPolicy"
        :rules="[{ required: true, message: '请选择负载均衡算法' }]"
      >
        <a-select v-model:value="formState.lbPolicy" class="field-full" placeholder="请选择负载均衡算法">
          <a-select-option value="round_robin">round_robin (普通轮询)</a-select-option>
          <a-select-option value="random">random (普通随机)</a-select-option>
          <a-select-option value="weighted_round_robin">weighted_round_robin (加权轮询)</a-select-option>
          <a-select-option value="weighted_random">weighted_random (加权随机)</a-select-option>
          <a-select-option value="least_connections">least_connections (最小连接数)</a-select-option>
          <a-select-option value="p2c">p2c (二次随机选择)</a-select-option>
        </a-select>
      </a-form-item>

      <a-form-item
        label="协议类型"
        name="protocol"
        :rules="[{ required: true, message: '请选择协议' }]"
        tooltip="仅作用于由服务发现衍生出来的动态兜底路由。如果为显式自定义路由，协议直接由路由 URI 的前缀决定，不受此配置影响。"
      >
        <a-select v-model:value="formState.protocol" class="field-full" placeholder="请选择协议">
          <a-select-option value="http">http (HTTP/1.1 协议)</a-select-option>
          <a-select-option value="h2">h2 (HTTP/2 协议)</a-select-option>
          <a-select-option value="websocket">websocket (WebSocket 协议)</a-select-option>
        </a-select>
      </a-form-item>

      <a-form-item label="启用 TLS 加密" name="tls">
        <a-switch v-model:checked="formState.tls" />
      </a-form-item>

      <a-divider orientation="left" class="section-divider">健康检查配置</a-divider>
      <a-form-item label="是否启用健康检查">
        <a-switch v-model:checked="formState.healthEnabled" />
      </a-form-item>
      <template v-if="formState.healthEnabled">
        <a-form-item label="检查类型">
          <a-select v-model:value="formState.healthCheck.type" class="field-full" placeholder="请选择检查类型">
            <a-select-option value="tcp">TCP</a-select-option>
            <a-select-option value="http">HTTP</a-select-option>
            <a-select-option value="https">HTTPS</a-select-option>
          </a-select>
        </a-form-item>
        <a-form-item
          v-if="formState.healthCheck.type === 'http' || formState.healthCheck.type === 'https'"
          label="检查路径"
        >
          <a-input v-model:value="formState.healthCheck.path" placeholder="/health" />
        </a-form-item>
        <a-form-item label="探测间隔(秒)">
          <a-input-number v-model:value="formState.healthCheck.interval_secs" class="field-full" :min="1" :max="120" />
        </a-form-item>
        <a-form-item label="探测超时(毫秒)">
          <a-input-number v-model:value="formState.healthCheck.timeout_ms" class="field-full" :min="500" :max="30000" />
        </a-form-item>
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="连续成功次数">
              <a-input-number v-model:value="formState.healthCheck.consecutive_success" class="field-full" :min="1" :max="10" />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="连续失败次数">
              <a-input-number v-model:value="formState.healthCheck.consecutive_failure" class="field-full" :min="1" :max="10" />
            </a-form-item>
          </a-col>
        </a-row>
        <a-form-item label="并发探测">
          <a-switch v-model:checked="formState.healthCheck.parallel" />
        </a-form-item>
      </template>

      <UpstreamTimeoutForm
        v-model:enabled="enableTimeout"
        v-model:keepalive-enabled="enableKeepalive"
        :model-value="formState.timeout"
        enable-hint="开启后可针对建连、读写和空闲连接自定义超时阈值，留空将采用全局默认配置"
      />

      <a-divider orientation="left" class="section-divider">上游重试策略</a-divider>
      <UpstreamRetryForm
        v-model:enabled="enableRetry"
        :model-value="formState.retry"
        enable-hint="开启后作为该服务的默认重试策略（可被路由级 retry 覆盖）"
      />

      <a-divider orientation="left" class="section-divider">上游 mTLS 双向认证</a-divider>
      <a-form-item label="自定义上游 TLS / mTLS 凭据">
        <a-switch v-model:checked="enableUpstreamTls" />
      </a-form-item>
      <template v-if="enableUpstreamTls">
        <a-form-item label="客户端证书路径 (client_cert)">
          <a-input v-model:value="formState.upstreamTls.client_cert" placeholder="可选，与 client_key 成对配置，如 /etc/galax/certs/client.crt" />
        </a-form-item>
        <a-form-item label="客户端私钥路径 (client_key)">
          <a-input v-model:value="formState.upstreamTls.client_key" placeholder="可选，与 client_cert 成对配置，如 /etc/galax/certs/client.key" />
        </a-form-item>
        <a-form-item label="上游 CA 根证书路径 (ca_cert)">
          <a-input v-model:value="formState.upstreamTls.ca_cert" placeholder="可选，校验上游服务端证书的自定义 CA 路径" />
        </a-form-item>
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="校验服务端证书">
              <a-switch v-model:checked="formState.upstreamTls.verify_cert" />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="校验服务端主机名">
              <a-switch v-model:checked="formState.upstreamTls.verify_hostname" />
            </a-form-item>
          </a-col>
        </a-row>
      </template>
    </a-form>
  </AppDrawer>
</template>

<script lang="ts" setup>
import { reactive, ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import UpstreamRetryForm from '../../../components/UpstreamRetryForm.vue';
import UpstreamTimeoutForm from '../../../components/UpstreamTimeoutForm.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import { useMutationFeedback } from '../../../composables/useMutationFeedback';
import { serviceApi } from '../../../api/console';
import type {
  HealthCheckConfig,
  ServiceConfigPayload,
  ServiceSummary,
  UpstreamTlsConfig,
} from '../../../types/console';
import {
  createEmptyRetryForm,
  hydrateRetryForm,
  serializeRetryForm,
  type RetryFormModel,
} from '../../../utils/upstreamRetry';
import {
  createEmptyTimeoutForm,
  hydrateTimeoutForm,
  serializeTimeoutForm,
  type TimeoutFormModel,
} from '../../../utils/upstreamTimeout';

const props = defineProps<{
  open: boolean;
  record: ServiceSummary | null;
}>();

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'saved'): void;
}>();

const { submitting, runAction } = useMutationFeedback();
const enableTimeout = ref(false);
const enableKeepalive = ref(false);
const enableRetry = ref(false);
const enableUpstreamTls = ref(false);
const formRef = ref();

interface UpstreamTlsFormModel {
  client_cert: string;
  client_key: string;
  ca_cert: string;
  verify_cert: boolean;
  verify_hostname: boolean;
}

interface ServiceConfigFormState {
  name: string;
  type: string;
  port: number;
  lbPolicy: string;
  protocol: string;
  tls: boolean;
  healthEnabled: boolean;
  healthCheck: HealthCheckConfig;
  timeout: TimeoutFormModel;
  retry: RetryFormModel;
  upstreamTls: UpstreamTlsFormModel;
}

const formState = reactive<ServiceConfigFormState>({
  name: '',
  type: 'Static',
  port: 80,
  lbPolicy: 'round_robin',
  protocol: 'http',
  tls: false,
  healthEnabled: false,
  healthCheck: {
    type: 'http',
    path: '/health',
    interval_secs: 10,
    timeout_ms: 2000,
    consecutive_success: 2,
    consecutive_failure: 3,
    parallel: false,
  },
  timeout: createEmptyTimeoutForm(),
  retry: createEmptyRetryForm(),
  upstreamTls: {
    client_cert: '',
    client_key: '',
    ca_cert: '',
    verify_cert: true,
    verify_hostname: true,
  },
});
const { isDirty, resetBaseline } = useFormDirty(() => ({
  form: formState,
  enableTimeout: enableTimeout.value,
  enableKeepalive: enableKeepalive.value,
  enableRetry: enableRetry.value,
  enableUpstreamTls: enableUpstreamTls.value,
}));

watch(
  () => [props.open, props.record] as const,
  ([isOpen, record]) => {
    if (!isOpen || !record) return;

    formState.name = record.name;
    formState.type = record.serviceType || 'Static';
    formState.port = record.port || 80;
    formState.lbPolicy = record.lb_policy || 'round_robin';
    formState.protocol = record.protocol || 'http';
    formState.tls = !!record.tls;

    // 健康检查配置
    if (record.health_check) {
      formState.healthEnabled = true;
      formState.healthCheck = {
        type: record.health_check.type || 'http',
        path: record.health_check.path || '/health',
        interval_secs: record.health_check.interval_secs || 10,
        timeout_ms: record.health_check.timeout_ms || 2000,
        consecutive_success: record.health_check.consecutive_success || 2,
        consecutive_failure: record.health_check.consecutive_failure || 3,
        parallel: record.health_check.parallel || false,
      };
    } else {
      formState.healthEnabled = false;
    }

    // 超时与保活配置加载
    const timeoutState = hydrateTimeoutForm(formState.timeout, record.timeout);
    enableTimeout.value = timeoutState.enabled;
    enableKeepalive.value = timeoutState.keepaliveEnabled;

    // 重试与上游 mTLS 配置加载
    enableRetry.value = hydrateRetryForm(formState.retry, record.retry);
    if (record.upstream_tls) {
      enableUpstreamTls.value = true;
      formState.upstreamTls = {
        client_cert: record.upstream_tls.client_cert || '',
        client_key: record.upstream_tls.client_key || '',
        ca_cert: record.upstream_tls.ca_cert || '',
        verify_cert: record.upstream_tls.verify_cert !== false,
        verify_hostname: record.upstream_tls.verify_hostname !== false,
      };
    } else {
      enableUpstreamTls.value = false;
      formState.upstreamTls = {
        client_cert: '',
        client_key: '',
        ca_cert: '',
        verify_cert: true,
        verify_hostname: true,
      };
    }
    resetBaseline();
  },
  { immediate: true }
);

function buildHealthCheckPayload(): HealthCheckConfig | null {
  if (!formState.healthEnabled) return null;
  const hc = formState.healthCheck;
  const base: HealthCheckConfig = {
    type: hc.type,
    interval_secs: hc.interval_secs,
    timeout_ms: hc.timeout_ms,
    consecutive_success: hc.consecutive_success,
    consecutive_failure: hc.consecutive_failure,
    parallel: hc.parallel,
  };
  // TCP 健康检查无需 path 字段，提交前剥离以避免后端校验冲突
  if (hc.type === 'tcp') return base;
  return { ...base, path: hc.path || '/health' };
}

function buildUpstreamTlsPayload(): UpstreamTlsConfig | null {
  if (!enableUpstreamTls.value) return null;
  const u = formState.upstreamTls;
  return {
    client_cert: u.client_cert.trim() || null,
    client_key: u.client_key.trim() || null,
    ca_cert: u.ca_cert.trim() || null,
    verify_cert: u.verify_cert,
    verify_hostname: u.verify_hostname,
  };
}

async function handleSubmit(): Promise<void> {
  try {
    await formRef.value.validate();
  } catch {
    message.warning('请检查表单中标红项，修正后再提交');
    return;
  }

  const payload: ServiceConfigPayload = {
    lb_policy: formState.lbPolicy,
    protocol: formState.protocol,
    tls: formState.tls,
    health_check: buildHealthCheckPayload(),
    timeout:
      serializeTimeoutForm(formState.timeout, enableTimeout.value, enableKeepalive.value) ?? null,
    retry: serializeRetryForm(formState.retry, enableRetry.value) ?? null,
    upstream_tls: buildUpstreamTlsPayload(),
  };

  await runAction({
    action: () => serviceApi.updateConfig(formState.name, payload),
    successMessage: '服务级配置修改成功',
    errorMessage: '修改服务配置失败',
    onSuccess: () => {
      emit('close');
      emit('saved');
    },
    refreshConfigStatus: true,
  });
}
</script>
