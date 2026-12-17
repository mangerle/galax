<template>
  <div>
    <a-divider orientation="left" style="font-size: 13px; color: #595959">{{ title }}</a-divider>
    <a-form-item :label="enableLabel">
      <a-switch v-model:checked="enabledModel" />
      <span style="margin-left: 8px; font-size: 12px; color: rgba(0,0,0,0.45)">{{ enableHint }}</span>
    </a-form-item>

    <div v-if="enabledModel" class="timeout-section">
      <a-row :gutter="12">
        <a-col :xs="24" :sm="12">
          <a-form-item label="建连超时 (秒)" style="margin-bottom: 12px">
            <a-input-number v-model:value="modelValue.connect" :min="1" :max="3600" placeholder="如 5" style="width: 100%" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="读超时 (秒)" style="margin-bottom: 12px">
            <a-input-number v-model:value="modelValue.read" :min="1" :max="3600" placeholder="如 30" style="width: 100%" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="写超时 (秒)" style="margin-bottom: 12px">
            <a-input-number v-model:value="modelValue.write" :min="1" :max="3600" placeholder="如 30" style="width: 100%" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="空闲超时 (秒)" style="margin-bottom: 12px">
            <a-input-number v-model:value="modelValue.idle" :min="1" :max="86400" placeholder="如 60" style="width: 100%" />
          </a-form-item>
        </a-col>
      </a-row>

      <a-form-item label="启用上游 TCP Keepalive" style="margin-bottom: 8px">
        <a-switch v-model:checked="keepaliveModel" size="small" />
        <span style="margin-left: 8px; font-size: 12px; color: rgba(0,0,0,0.45)">针对长连接上游探测死连接</span>
      </a-form-item>

      <a-row v-if="keepaliveModel" :gutter="12">
        <a-col :xs="24" :sm="8">
          <a-form-item label="空闲探测 (秒)" style="margin-bottom: 0">
            <a-input-number v-model:value="modelValue.tcpKeepalive.idle" :min="1" :max="86400" placeholder="如 60" style="width: 100%" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="探测间隔 (秒)" style="margin-bottom: 0">
            <a-input-number v-model:value="modelValue.tcpKeepalive.interval" :min="1" :max="3600" placeholder="如 15" style="width: 100%" />
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="最大失败次数" style="margin-bottom: 0">
            <a-input-number v-model:value="modelValue.tcpKeepalive.count" :min="1" :max="100" placeholder="如 3" style="width: 100%" />
          </a-form-item>
        </a-col>
      </a-row>
    </div>
  </div>
</template>

<script lang="ts" setup>
import { computed } from 'vue';
import type { RouteTimeoutConfig } from '../utils/routeCodec';

export interface TimeoutFormModel {
  connect?: number;
  read?: number;
  write?: number;
  idle?: number;
  tcpKeepalive: {
    idle?: number;
    interval?: number;
    count?: number;
  };
}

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

<script lang="ts">
export function createEmptyTimeoutForm(): TimeoutFormModel {
  return {
    connect: undefined,
    read: undefined,
    write: undefined,
    idle: undefined,
    tcpKeepalive: {
      idle: undefined,
      interval: undefined,
      count: undefined,
    },
  };
}

export function hydrateTimeoutForm(
  target: TimeoutFormModel,
  source?: RouteTimeoutConfig | null
): { enabled: boolean; keepaliveEnabled: boolean } {
  if (!source) {
    Object.assign(target, createEmptyTimeoutForm());
    return { enabled: false, keepaliveEnabled: false };
  }
  target.connect = source.connect ?? undefined;
  target.read = source.read ?? undefined;
  target.write = source.write ?? undefined;
  target.idle = source.idle ?? undefined;
  const tk = source.tcp_keepalive;
  target.tcpKeepalive = {
    idle: tk?.idle ?? undefined,
    interval: tk?.interval ?? undefined,
    count: tk?.count ?? undefined,
  };
  const keepaliveEnabled = Boolean(tk && (tk.idle || tk.interval || tk.count));
  return { enabled: true, keepaliveEnabled };
}

/**
 * 将超时表单序列化为后端 `TimeoutConfig`。
 * 只要 Keepalive 开关开启且 idle/interval/count 任一字段有效即序列化，修复旧实现仅检查 idle 导致静默丢弃的问题。
 */
export function serializeTimeoutForm(
  form: TimeoutFormModel,
  enabled: boolean,
  keepaliveEnabled: boolean
): RouteTimeoutConfig | undefined {
  if (!enabled) return undefined;
  const tk = form.tcpKeepalive;
  const hasKeepalive = keepaliveEnabled && Boolean(tk.idle || tk.interval || tk.count);
  const timeout: RouteTimeoutConfig = {};
  if (form.connect) timeout.connect = form.connect;
  if (form.read) timeout.read = form.read;
  if (form.write) timeout.write = form.write;
  if (form.idle) timeout.idle = form.idle;
  if (hasKeepalive) {
    timeout.tcp_keepalive = {};
    if (tk.idle) timeout.tcp_keepalive.idle = tk.idle;
    if (tk.interval) timeout.tcp_keepalive.interval = tk.interval;
    if (tk.count) timeout.tcp_keepalive.count = tk.count;
  }
  return Object.keys(timeout).length > 0 ? timeout : undefined;
}
</script>

<style scoped>
.timeout-section {
  background: var(--color-bg-subtle);
  border: 1px solid var(--color-border);
  border-radius: 6px;
  padding: 12px 12px 14px;
  margin-bottom: 16px;
}
</style>
