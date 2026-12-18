<template>
  <div>
    <a-divider orientation="left" class="timeout-divider">{{ title }}</a-divider>
    <a-form-item :label="enableLabel">
      <a-switch v-model:checked="enabledModel" />
      <span class="form-hint">{{ enableHint }}</span>
    </a-form-item>

    <div v-if="enabledModel" class="timeout-section">
      <a-row :gutter="[12, 0]">
        <a-col :xs="24" :sm="12">
          <a-form-item label="建连超时 (秒)" class="compact-form-item">
            <a-input-number v-model:value="modelValue.connect" class="field-full" :min="1" :max="3600" placeholder="如 5" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="读超时 (秒)" class="compact-form-item">
            <a-input-number v-model:value="modelValue.read" class="field-full" :min="1" :max="3600" placeholder="如 30" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="写超时 (秒)" class="compact-form-item">
            <a-input-number v-model:value="modelValue.write" class="field-full" :min="1" :max="3600" placeholder="如 30" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="空闲超时 (秒)" class="compact-form-item">
            <a-input-number v-model:value="modelValue.idle" class="field-full" :min="1" :max="86400" placeholder="如 60" />
          </a-form-item>
        </a-col>
      </a-row>

      <a-form-item label="启用上游 TCP Keepalive" class="compact-form-item">
        <a-switch v-model:checked="keepaliveModel" size="small" />
        <span class="form-hint">针对长连接上游探测死连接</span>
      </a-form-item>

      <a-row v-if="keepaliveModel" :gutter="[12, 0]">
        <a-col :xs="24" :sm="8">
          <a-form-item label="空闲探测 (秒)" class="compact-form-item">
            <a-input-number v-model:value="modelValue.tcpKeepalive.idle" class="field-full" :min="1" :max="86400" placeholder="如 60" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="探测间隔 (秒)" class="compact-form-item">
            <a-input-number v-model:value="modelValue.tcpKeepalive.interval" class="field-full" :min="1" :max="3600" placeholder="如 15" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="最大失败次数" class="compact-form-item">
            <a-input-number v-model:value="modelValue.tcpKeepalive.count" class="field-full" :min="1" :max="100" placeholder="如 3" />
          </a-form-item>
        </a-col>
      </a-row>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { computed } from 'vue';
import type { TimeoutFormModel } from '../utils/upstreamTimeout';

const props = withDefaults(
  defineProps<{
    modelValue: TimeoutFormModel;
    enabled: boolean;
    keepaliveEnabled: boolean;
    title?: string;
    enableLabel?: string;
    enableHint?: string;
  }>(),
  {
    title: '上游连接与超时策略',
    enableLabel: '覆写连接超时',
    enableHint: '关闭时继承全局默认超时配置',
  }
);

const emit = defineEmits<{
  (e: 'update:enabled', value: boolean): void;
  (e: 'update:keepaliveEnabled', value: boolean): void;
}>();

const enabledModel = computed({
  get: () => props.enabled,
  set: (val: boolean) => emit('update:enabled', val),
});

const keepaliveModel = computed({
  get: () => props.keepaliveEnabled,
  set: (val: boolean) => emit('update:keepaliveEnabled', val),
});
</script>

<style scoped>
.timeout-divider {
  margin: var(--space-4) 0 var(--space-3);
  font-size: var(--font-size-sm);
  color: var(--color-text-secondary);
}

.timeout-divider :deep(.ant-divider-inner-text) {
  font-weight: 600;
}

.timeout-section {
  padding: var(--space-3) var(--space-3) var(--space-1);
  margin-bottom: var(--space-4);
  background: var(--color-bg-subtle);
  border: 1px solid var(--color-border);
  border-radius: var(--radius-md);
}

.compact-form-item {
  margin-bottom: var(--space-3);
}

.field-full {
  width: 100%;
}
</style>
