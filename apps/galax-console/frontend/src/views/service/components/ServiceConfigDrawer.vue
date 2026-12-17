<template>
  <!-- 编辑服务级配置抽屉表单 -->
  <AppDrawer
    ref="drawerRef"
    title="编辑服务级配置"
    :width="480"
    :open="open"
    :dirty="isDirty"
    :submitting="submitting"
    @close="emit('close')"
  >
    <a-form :model="formState" layout="vertical" ref="formRef">
      <!-- 服务名称 -->
      <a-form-item label="服务名称">
        <a-input v-model:value="formState.name" disabled />
      </a-form-item>

      <!-- 服务发现类型 -->
      <a-form-item label="服务发现类型">
        <a-input v-model:value="formState.type" disabled />
      </a-form-item>

      <!-- 服务端口 -->
      <a-form-item label="服务物理端口">
        <a-input-number v-model:value="formState.port" style="width: 100%" disabled />
      </a-form-item>

      <!-- 负载均衡策略 (lbPolicy) -->
      <a-form-item label="负载均衡算法" name="lbPolicy" required>
        <a-select v-model:value="formState.lbPolicy" placeholder="请选择负载均衡算法" style="width: 100%">
          <a-select-option value="round_robin">round_robin (普通轮询)</a-select-option>
          <a-select-option value="random">random (普通随机)</a-select-option>
          <a-select-option value="weighted_round_robin">weighted_round_robin (加权轮询)</a-select-option>
          <a-select-option value="weighted_random">weighted_random (加权随机)</a-select-option>
          <a-select-option value="least_connections">least_connections (最小连接数)</a-select-option>
          <a-select-option value="p2c">p2c (二次随机选择)</a-select-option>
        </a-select>
      </a-form-item>

      <!-- 兜底路由协议 (protocol) -->
      <a-form-item
        label="协议类型"
        name="protocol"
        tooltip="仅作用于由服务发现衍生出来的动态兜底路由。如果为显式自定义路由，协议直接由路由 URI 的前缀决定，不受此配置影响。"
      >
        <a-select v-model:value="formState.protocol" placeholder="请选择协议" style="width: 100%">
          <a-select-option value="http">http (HTTP/1.1 协议)</a-select-option>
          <a-select-option value="h2">h2 (HTTP/2 协议)</a-select-option>
          <a-select-option value="websocket">websocket (WebSocket 协议)</a-select-option>
        </a-select>
      </a-form-item>

      <!-- 启用 TLS 加密 (tls) -->
      <a-form-item label="启用 TLS 加密" name="tls">
        <a-switch v-model:checked="formState.tls" />
      </a-form-item>

      <!-- 健康检查配置 -->
      <a-divider orientation="left">健康检查配置</a-divider>
      <a-form-item label="是否启用健康检查">
        <a-switch v-model:checked="formState.healthEnabled" />
      </a-form-item>
      <template v-if="formState.healthEnabled">
        <a-form-item label="检查类型">
          <a-select v-model:value="formState.healthCheck.type" placeholder="请选择检查类型" style="width: 100%">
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
          <a-input-number v-model:value="formState.healthCheck.interval_secs" :min="1" :max="120" style="width: 100%" />
        </a-form-item>
        <a-form-item label="探测超时(毫秒)">
          <a-input-number v-model:value="formState.healthCheck.timeout_ms" :min="500" :max="30000" style="width: 100%" />
        </a-form-item>
        <a-row :gutter="16">
          <a-col :xs="24" :sm="12">
            <a-form-item label="连续成功次数">
              <a-input-number v-model:value="formState.healthCheck.consecutive_success" :min="1" :max="10" style="width: 100%" />
            </a-form-item>
          </a-col>
          <a-col :xs="24" :sm="12">
            <a-form-item label="连续失败次数">
              <a-input-number v-model:value="formState.healthCheck.consecutive_failure" :min="1" :max="10" style="width: 100%" />
            </a-form-item>
          </a-col>
        </a-row>
        <a-form-item label="并发探测">
          <a-switch v-model:checked="formState.healthCheck.parallel" />
        </a-form-item>
      </template>

      <!-- 超时与保活配置 -->
      <UpstreamTimeoutForm
        v-model:enabled="enableTimeout"
        v-model:keepalive-enabled="enableKeepalive"
        :model-value="formState.timeout"
        enable-hint="开启后可针对建连、读写和空闲连接自定义超时阈值，留空将采用全局默认配置"
      />
    </a-form>

    <template #extra>
      <a-space>
        <a-button :disabled="submitting" @click="requestClose">取消</a-button>
        <a-button type="primary" :loading="submitting" @click="handleSubmit">确认</a-button>
      </a-space>
    </template>
  </AppDrawer>
</template>

<script lang="ts" setup>
import { reactive, ref, watch } from 'vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import { message } from 'ant-design-vue';
import { serviceApi } from '../../../api/console';
import { getErrorMessage } from '../../../utils/request';
import type { ServiceSummary } from '../../../types/console';
import UpstreamTimeoutForm, {
  createEmptyTimeoutForm,
  hydrateTimeoutForm,
  serializeTimeoutForm,
  type TimeoutFormModel,
} from '../../../components/UpstreamTimeoutForm.vue';

const props = defineProps<{
  open: boolean;
  record: ServiceSummary | null;
}>();

const emit = defineEmits<{
  (e: 'close'): void;
  (e: 'saved'): void;
}>();

const submitting = ref(false);
const enableTimeout = ref(false);
const enableKeepalive = ref(false);
const formRef = ref();

const formState = reactive({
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
  timeout: createEmptyTimeoutForm() as TimeoutFormModel,
});
const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const { isDirty, resetBaseline } = useFormDirty(() => ({
  form: formState,
  enableTimeout: enableTimeout.value,
  enableKeepalive: enableKeepalive.value,
}));
const requestClose = () => {
  drawerRef.value?.requestClose();
};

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
    resetBaseline();
  },
  { immediate: true }
);

const handleSubmit = async () => {
  try {
    await formRef.value.validate();
  } catch {
    return;
  }

  let healthCheckPayload: Record<string, unknown> | null = null;
  if (formState.healthEnabled) {
    const { path, ...rest } = formState.healthCheck;
    // TCP 健康检查无需 path 字段，提交前剥离以避免后端校验冲突
    healthCheckPayload = formState.healthCheck.type === 'tcp' ? rest : { ...rest, path };
  }

  const payload = {
    lb_policy: formState.lbPolicy,
    protocol: formState.protocol,
    tls: formState.tls,
    health_check: healthCheckPayload,
    timeout: serializeTimeoutForm(formState.timeout, enableTimeout.value, enableKeepalive.value) ?? null,
  };

  submitting.value = true;
  try {
    await serviceApi.updateConfig(formState.name, payload as any);
    message.success('服务级配置修改成功');
    emit('close');
    emit('saved');
  } catch (err: unknown) {
    message.error(getErrorMessage(err, '修改服务配置失败'));
  } finally {
    submitting.value = false;
  }
};
</script>
