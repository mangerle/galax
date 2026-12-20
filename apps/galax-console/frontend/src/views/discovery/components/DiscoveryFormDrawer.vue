<template>
  <AppDrawer
    :open="open"
    :title="mode === 'add' ? '新增服务来源' : '编辑服务来源'"
    size="md"
    :dirty="isDirty"
    :submitting="submitting"
    :submit-text="mode === 'add' ? '创建' : '保存'"
    @close="emit('close')"
    @submit="handleSubmit"
  >
    <a-form layout="vertical" class="discovery-form">
      <a-form-item label="启用状态">
        <div class="switch-row">
          <span>是否启用该服务发现源（禁用时不发起任何网络连接与探测）</span>
          <a-switch v-model:checked="formState.enabled" />
        </div>
      </a-form-item>

      <a-form-item label="来源类型">
        <a-radio-group v-model:value="formState.type" button-style="solid">
          <a-radio-button value="Static">
            <ClusterOutlined class="option-icon" />静态 (Static)
          </a-radio-button>
          <a-radio-button value="Nacos">
            <CloudServerOutlined class="option-icon" />Nacos
          </a-radio-button>
          <a-radio-button value="Eureka">
            <CompassOutlined class="option-icon" />Eureka
          </a-radio-button>
          <a-radio-button value="Dns">
            <GlobalOutlined class="option-icon" />DNS
          </a-radio-button>
          <a-radio-button value="Kubernetes">
            <DeploymentUnitOutlined class="option-icon" />Kubernetes
          </a-radio-button>
        </a-radio-group>
      </a-form-item>

      <a-form-item label="来源 ID" required>
        <a-input
          v-model:value="formState.id"
          placeholder="唯一标识，如 prod-nacos / static-gateway / eureka-center"
        />
      </a-form-item>

      <NacosSourceFields
        v-if="formState.type === 'Nacos'"
        :model-value="formState.nacosConfig"
        :mode="mode"
      />
      <EurekaSourceFields
        v-else-if="formState.type === 'Eureka'"
        :model-value="formState.eurekaConfig"
        :mode="mode"
      />
      <DnsSourceFields
        v-else-if="formState.type === 'Dns'"
        :model-value="formState.dnsConfig"
      />
      <KubernetesSourceFields
        v-else-if="formState.type === 'Kubernetes'"
        :model-value="formState.kubernetesConfig"
        :mode="mode"
      />
      <StaticSourceFields v-else :model-value="formState.staticConfig" />
    </a-form>
  </AppDrawer>
</template>

<script setup lang="ts">
import { ref, watch } from 'vue';
import { message } from 'ant-design-vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import {
  CloudServerOutlined,
  ClusterOutlined,
  CompassOutlined,
  DeploymentUnitOutlined,
  GlobalOutlined,
} from '@ant-design/icons-vue';
import type { DiscoverySourceSummary } from '../../../types/console';
import DnsSourceFields from './DnsSourceFields.vue';
import EurekaSourceFields from './EurekaSourceFields.vue';
import KubernetesSourceFields from './KubernetesSourceFields.vue';
import NacosSourceFields from './NacosSourceFields.vue';
import StaticSourceFields from './StaticSourceFields.vue';
import {
  buildDiscoveryPayload,
  createEmptyDiscoveryForm,
  hydrateDiscoveryForm,
  type DiscoveryFormState,
} from './discoveryFormTypes';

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

const formState = ref<DiscoveryFormState>(createEmptyDiscoveryForm());
const { isDirty, resetBaseline } = useFormDirty(() => formState.value);

watch(
  () => [props.open, props.mode, props.record] as const,
  ([isOpen, mode, record]) => {
    if (!isOpen) return;
    if (mode === 'add' || !record) {
      formState.value = createEmptyDiscoveryForm();
      resetBaseline();
      return;
    }
    formState.value = hydrateDiscoveryForm(record);
    resetBaseline();
  },
  { immediate: true }
);

const handleSubmit = () => {
  const result = buildDiscoveryPayload(formState.value);
  if (!result.ok) {
    message.warning(result.warning);
    return;
  }
  emit('submit', result.payload);
};
</script>

<style scoped>
.discovery-form {
  padding-bottom: var(--space-2);
}

.option-icon {
  margin-right: var(--space-1);
}
</style>
