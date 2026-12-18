<template>
  <div>
    <a-divider orientation="left" class="section-divider">{{ title }}</a-divider>
    <a-form-item :label="enableLabel">
      <span class="readonly-value">{{ state.enabled ? '已开启' : '未开启' }}</span>
      <span class="form-hint">{{ enableHintText }}</span>
    </a-form-item>

    <template v-if="state.enabled">
      <a-row :gutter="[12, 0]">
        <a-col :xs="24" :sm="12">
          <a-form-item label="建连超时 (秒)">
            <span class="readonly-value numeric-text">{{ formatField(state.model.connect) }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="读超时 (秒)">
            <span class="readonly-value numeric-text">{{ formatField(state.model.read) }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="写超时 (秒)">
            <span class="readonly-value numeric-text">{{ formatField(state.model.write) }}</span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="12">
          <a-form-item label="空闲超时 (秒)">
            <span class="readonly-value numeric-text">{{ formatField(state.model.idle) }}</span>
          </a-form-item>
        </a-col>
      </a-row>

      <a-form-item label="启用上游 TCP Keepalive">
        <span class="readonly-value">{{ state.keepaliveEnabled ? '已开启' : '未开启' }}</span>
        <span class="form-hint">针对长连接上游探测死连接</span>
      </a-form-item>

      <a-row v-if="state.keepaliveEnabled" :gutter="[12, 0]">
        <a-col :xs="24" :sm="8">
          <a-form-item label="空闲探测 (秒)">
            <span class="readonly-value numeric-text">
              {{ formatField(state.model.tcpKeepalive.idle) }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="探测间隔 (秒)">
            <span class="readonly-value numeric-text">
              {{ formatField(state.model.tcpKeepalive.interval) }}
            </span>
          </a-form-item>
        </a-col>
        <a-col :xs="24" :sm="8">
          <a-form-item label="最大失败次数">
            <span class="readonly-value numeric-text">
              {{ formatField(state.model.tcpKeepalive.count) }}
            </span>
          </a-form-item>
        </a-col>
      </a-row>
    </template>
  </div>
</template>

<script setup lang="ts">
import { computed } from 'vue';
import type { RouteTimeoutConfig } from '../utils/routeCodec';
import { summarizeKeepalive, summarizeTimeout } from '../utils/timeoutSummary';
import { createEmptyTimeoutForm, hydrateTimeoutForm } from '../utils/upstreamTimeout';

const props = withDefaults(
  defineProps<{
    timeout?: RouteTimeoutConfig | null;
    title?: string;
    enableLabel?: string;
    enableHint?: string;
  }>(),
  {
    timeout: null,
    title: '上游连接与超时策略',
    enableLabel: '覆写连接超时',
    enableHint: '',
  }
);

const state = computed(() => {
  const model = createEmptyTimeoutForm();
  const flags = hydrateTimeoutForm(model, props.timeout);
  return { model, enabled: flags.enabled, keepaliveEnabled: flags.keepaliveEnabled };
});

const timeoutSummary = computed(() => {
  const base = summarizeTimeout(props.timeout);
  if (!state.value.keepaliveEnabled) {
    return base;
  }
  return `${base}；TCP Keepalive：${summarizeKeepalive(props.timeout)}`;
});

// 已开启时用当前超时摘要替代说明文案，未开启时保留启用说明
const enableHintText = computed(() =>
  state.value.enabled ? timeoutSummary.value : props.enableHint
);

function formatField(value: number | undefined): string {
  return value != null ? String(value) : '使用默认';
}
</script>
