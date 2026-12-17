<template>
  <AppDrawer
    ref="drawerRef"
    :open="open"
    :title="mode === 'add' ? '新增服务来源' : '编辑服务来源'"
    :width="680"
    :dirty="isDirty"
    :submitting="submitting"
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
      <StaticSourceFields
        v-else
        :model-value="formState.staticConfig"
      />
    </a-form>

    <template #footer>
      <div class="drawer-footer">
        <a-space>
          <a-button :disabled="submitting" @click="requestClose">取消</a-button>
          <a-button type="primary" :loading="submitting" @click="handleSubmit">保存配置</a-button>
        </a-space>
      </div>
    </template>
  </AppDrawer>
</template>

<script setup lang="ts">
import { ref, watch } from 'vue';
import AppDrawer from '../../../components/AppDrawer.vue';
import { useFormDirty } from '../../../composables/useFormDirty';
import { message } from 'ant-design-vue';
import {
  CloudServerOutlined,
  ClusterOutlined,
  CompassOutlined,
  GlobalOutlined,
} from '@ant-design/icons-vue';
import type { DiscoverySourceSummary } from '../../../types/console';
import DnsSourceFields from './DnsSourceFields.vue';
import EurekaSourceFields from './EurekaSourceFields.vue';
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
const drawerRef = ref<InstanceType<typeof AppDrawer> | null>(null);
const { isDirty, resetBaseline } = useFormDirty(() => formState.value);
const requestClose = () => {
  drawerRef.value?.requestClose();
};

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
  padding-bottom: 24px;
}

.drawer-footer {
  display: flex;
  justify-content: flex-end;
}
</style>
